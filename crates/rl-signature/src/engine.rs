//! QuickJS sandbox: runs the preprocessed player as a whole, leaving the `n`/`sig` solvers behind
//! (plan [J2] step 5).
//!
//! Security: YouTube's script is foreign code. `rquickjs` only sets up the language's own objects
//! (`Context::full` = Date, RegExp, JSON, Proxy, Map/Set, TypedArray, Promise…); QuickJS's
//! `std`/`os` modules (files, network, processes, timers) are not compiled at all in this version,
//! and no loader is installed → the script has no access to the outside world. Memory limit via
//! `set_memory_limit`, stack limit via `set_max_stack_size`, time limit via the interrupt handler
//! (separate durations for setup and for each call).
//!
//! `Engine` is not `Send`: it stays on the thread that created it (see `pool`).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rquickjs::context::EvalOptions;
use rquickjs::{Context, Ctx, Function, Object, Runtime, Value};

/// Kind of value to solve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// The `n` parameter in the URL (throttling).
    N,
    /// The `s` in `signatureCipher` (ciphered signature).
    Sig,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::N => "n",
            Kind::Sig => "sig",
        }
    }
}

/// Sandbox limits.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Upper limit of the QuickJS heap memory (bytes).
    pub memory: usize,
    /// Upper limit of the QuickJS stack (bytes); must be smaller than the thread's stack.
    pub stack: usize,
    /// Time for setting up the script (running the whole player).
    pub setup: Duration,
    /// Time for a single `n`/`sig` call.
    pub call: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            memory: 128 * 1024 * 1024,
            stack: 4 * 1024 * 1024,
            setup: Duration::from_secs(5),
            call: Duration::from_secs(1),
        }
    }
}

/// Where the solvers live on the global object.
const RESULT_NAME: &str = "__rezaletlink_solvers";

/// A player's set-up solvers (a single QuickJS runtime + context).
pub struct Engine {
    // Field order = drop order: the context must be dropped before the runtime.
    context: Context,
    runtime: Runtime,
    /// Interrupt deadline (nanoseconds since `base`); `u64::MAX` = unlimited.
    deadline: Arc<AtomicU64>,
    base: Instant,
    call_time: Duration,
    /// A time or memory limit was exceeded: this engine must be dropped and rebuilt.
    broken: bool,
}

impl Engine {
    /// Runs the preprocessed code in a new QuickJS runtime.
    pub fn build(code: &str, s: &Limits) -> Result<Engine, String> {
        let runtime = Runtime::new().map_err(|e| format!("QuickJS: {e}"))?;
        runtime.set_memory_limit(s.memory);
        runtime.set_max_stack_size(s.stack);
        let base = Instant::now();
        let deadline = Arc::new(AtomicU64::new(u64::MAX));
        let h = deadline.clone();
        runtime.set_interrupt_handler(Some(Box::new(move || {
            base.elapsed().as_nanos() as u64 > h.load(Ordering::Relaxed)
        })));
        let context = Context::full(&runtime).map_err(|e| format!("QuickJS context: {e}"))?;
        let mut m = Engine {
            context,
            runtime,
            deadline,
            base,
            call_time: s.call,
            broken: false,
        };
        let source = format!("(function(_result){{\n{code}\n}})");
        let t = Instant::now();
        m.set_deadline(s.setup);
        let result = m.context.with(|c| {
            let mut options = EvalOptions::default();
            // The player is written in sloppy mode; rquickjs defaults to strict mode.
            options.strict = false;
            options.global = true;
            let f: Function = c
                .eval_with_options(source, options)
                .map_err(|e| error_text(&c, e))?;
            let solvers = Object::new(c.clone()).map_err(|e| error_text(&c, e))?;
            f.call::<_, ()>((solvers.clone(),))
                .map_err(|e| error_text(&c, e))?;
            for kind in [Kind::N, Kind::Sig] {
                let v: Value = solvers.get(kind.name()).map_err(|e| error_text(&c, e))?;
                if !v.is_function() {
                    return Err(format!("{} solver was not set up", kind.name()));
                }
            }
            c.globals()
                .set(RESULT_NAME, solvers)
                .map_err(|e| error_text(&c, e))
        });
        m.clear_deadline();
        result.map_err(|h| m.limit_note(h, t.elapsed(), s.setup, "setup"))?;
        Ok(m)
    }

    /// Solves `n` or `sig`.
    pub fn solve(&mut self, kind: Kind, input: &str) -> Result<String, String> {
        let t = Instant::now();
        self.set_deadline(self.call_time);
        let result = self.context.with(|c| {
            let solvers: Object = c
                .globals()
                .get(RESULT_NAME)
                .map_err(|e| error_text(&c, e))?;
            let f: Function = solvers.get(kind.name()).map_err(|e| error_text(&c, e))?;
            let v: Value = f.call((input,)).map_err(|e| error_text(&c, e))?;
            match v.as_string() {
                Some(s) => s.to_string().map_err(|e| error_text(&c, e)),
                None => Err(format!(
                    "{} solver did not return a string: {v:?}",
                    kind.name()
                )),
            }
        });
        self.clear_deadline();
        let time = self.call_time;
        result.map_err(|h| self.limit_note(h, t.elapsed(), time, kind.name()))
    }

    /// `true` if a time or memory limit was hit; the engine must be dropped.
    pub fn is_broken(&self) -> bool {
        self.broken
    }

    /// Memory used by QuickJS (bytes).
    pub fn memory(&self) -> u64 {
        self.runtime.memory_usage().memory_used_size as u64
    }

    fn set_deadline(&self, time: Duration) {
        let at = (self.base.elapsed() + time).as_nanos() as u64;
        self.deadline.store(at, Ordering::Relaxed);
    }

    fn clear_deadline(&self) {
        self.deadline.store(u64::MAX, Ordering::Relaxed);
    }

    fn limit_note(
        &mut self,
        error: String,
        elapsed: Duration,
        time: Duration,
        job: &str,
    ) -> String {
        if elapsed >= time {
            self.broken = true;
            format!(
                "{job}: time limit exceeded ({} ms): {error}",
                time.as_millis()
            )
        } else if error.contains("out of memory") {
            self.broken = true;
            format!("{job}: memory limit exceeded: {error}")
        } else if error.contains("stack overflow") {
            self.broken = true;
            format!("{job}: stack limit exceeded: {error}")
        } else {
            format!("{job}: {error}")
        }
    }
}

/// Turns a QuickJS error into readable text (the thrown value may be an `Error` or a plain string).
fn error_text(c: &Ctx<'_>, e: rquickjs::Error) -> String {
    if !e.is_exception() {
        return e.to_string();
    }
    let v = c.catch();
    if let Some(s) = v.as_string() {
        return s.to_string().unwrap_or_default();
    }
    if let Some(o) = v.as_object() {
        let name: Option<String> = o.get("name").ok();
        let message: Option<String> = o.get("message").ok();
        let stack: Option<String> = o.get("stack").ok();
        let mut m = format!(
            "{}: {}",
            name.unwrap_or_else(|| "Error".into()),
            message.unwrap_or_default()
        );
        if let Some(y) = stack.filter(|y| !y.is_empty()) {
            m.push_str(" | ");
            m.push_str(y.lines().take(3).collect::<Vec<_>>().join(" ").trim());
        }
        return m;
    }
    format!("{v:?}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limited(memory: usize, setup_ms: u64, call_ms: u64) -> Limits {
        Limits {
            memory,
            stack: 1024 * 1024,
            setup: Duration::from_millis(setup_ms),
            call: Duration::from_millis(call_ms),
        }
    }

    const SIMPLE: &str = "_result.n = function(x){ return x.split('').reverse().join(''); };\n\
        _result.sig = function(x){ if (x === 'forever') { for(;;){} } if (x === 'memory') { var a=[]; for(;;){ a.push(new Array(100000).fill(1)); } } if (x === 'throw') { throw 'my own error'; } return x + '!'; };";

    #[test]
    fn runs_and_error_text() {
        let mut m = Engine::build(SIMPLE, &limited(64 << 20, 2000, 500)).unwrap();
        assert_eq!(m.solve(Kind::N, "abc").unwrap(), "cba");
        assert_eq!(m.solve(Kind::Sig, "\u{0}x%").unwrap(), "\u{0}x%!");
        let h = m.solve(Kind::Sig, "throw").unwrap_err();
        assert!(h.contains("my own error"), "{h}");
        assert!(!m.is_broken());
        assert!(m.memory() > 0);
    }

    #[test]
    fn infinite_loop_is_interrupted() {
        let mut m = Engine::build(SIMPLE, &limited(64 << 20, 2000, 200)).unwrap();
        let t = Instant::now();
        let h = m.solve(Kind::Sig, "forever").unwrap_err();
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
        assert!(h.contains("time limit"), "{h}");
        assert!(m.is_broken());
    }

    #[test]
    fn infinite_loop_in_setup_is_interrupted() {
        let t = Instant::now();
        let h = Engine::build("for(;;){}", &limited(64 << 20, 200, 200))
            .err()
            .unwrap();
        assert!(t.elapsed() < Duration::from_secs(3));
        assert!(h.contains("time limit"), "{h}");
    }

    #[test]
    fn memory_limit() {
        let mut m = Engine::build(SIMPLE, &limited(32 << 20, 2000, 5000)).unwrap();
        let h = m.solve(Kind::Sig, "memory").unwrap_err();
        assert!(h.contains("memory limit"), "{h}");
        assert!(m.is_broken());
    }

    #[test]
    fn no_outside_world() {
        // No std/os modules and no browser/Deno objects.
        let code = "_result.n = function(){ return [typeof require, typeof std, typeof os, typeof fetch, typeof XMLHttpRequest, typeof import_meta].join(','); }; _result.sig = _result.n;";
        let mut m = Engine::build(code, &Limits::default()).unwrap();
        assert_eq!(
            m.solve(Kind::N, "").unwrap(),
            "undefined,undefined,undefined,undefined,undefined,undefined"
        );
    }
}
