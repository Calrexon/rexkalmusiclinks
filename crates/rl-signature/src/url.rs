//! Rewriting the stream URL — WHATWG `URLSearchParams` behaviour, for exactly the same result as
//! yt-cipher `resolveUrl`: the query is read as `application/x-www-form-urlencoded`; when one
//! parameter changes, **the whole query** is re-encoded (every byte other than letters, digits and
//! `*-._` becomes `%XX`, space becomes `+`). yt-cipher order: the signature is set (`sp`, else the
//! `sp` in the URL, else `sig`), `s` is deleted, then `n` is replaced with the solved one.

/// URL with a parsed query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    /// The part before `?`.
    prefix: String,
    pairs: Vec<(String, String)>,
    /// `#…` (if any, including `#`).
    fragment: String,
    /// Whether the query was changed (if not, the URL is returned as is).
    changed: bool,
    original: String,
}

impl Url {
    pub fn parse(url: &str) -> Url {
        let (body, fragment) = match url.find('#') {
            Some(i) => (&url[..i], &url[i..]),
            None => (url, ""),
        };
        let (prefix, query) = match body.find('?') {
            Some(i) => (&body[..i], &body[i + 1..]),
            None => (body, ""),
        };
        Url {
            prefix: prefix.to_owned(),
            pairs: parse_query(query),
            fragment: fragment.to_owned(),
            changed: false,
            original: url.to_owned(),
        }
    }

    /// Returns the first value of `name` (`URLSearchParams.get`).
    pub fn get(&self, name: &str) -> Option<&str> {
        self.pairs
            .iter()
            .find(|(a, _)| a == name)
            .map(|(_, d)| d.as_str())
    }

    /// `URLSearchParams.set`: the first match's value changes, later ones are deleted; appended at
    /// the end if missing.
    pub fn set(&mut self, name: &str, value: &str) {
        self.changed = true;
        match self.pairs.iter().position(|(a, _)| a == name) {
            Some(i) => {
                self.pairs[i].1 = value.to_owned();
                let mut j = 0;
                self.pairs.retain(|(a, _)| {
                    let keep = j <= i || a != name;
                    j += 1;
                    keep
                });
            }
            None => self.pairs.push((name.to_owned(), value.to_owned())),
        }
    }

    /// `URLSearchParams.delete`: every `name` pair is deleted.
    pub fn delete(&mut self, name: &str) {
        self.changed = true;
        self.pairs.retain(|(a, _)| a != name);
    }

    /// The URL text (`URL.href`).
    pub fn href(&self) -> String {
        if !self.changed {
            return self.original.clone();
        }
        let query = encode_query(&self.pairs);
        let mut s = self.prefix.clone();
        if !query.is_empty() {
            s.push('?');
            s.push_str(&query);
        }
        s.push_str(&self.fragment);
        s
    }
}

/// The URL part of yt-cipher `resolveUrl`. `signature`: (solved signature, signature key `sp`);
/// `n`: solved `n` (if the URL has an `n`, the caller solves it, see [`Url::get`]).
pub fn rewrite(url: &str, signature: Option<(&str, Option<&str>)>, n: Option<&str>) -> String {
    let mut a = Url::parse(url);
    if let Some((solved, key)) = signature {
        let key = key
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| a.get("sp").map(str::to_owned))
            .unwrap_or_else(|| "sig".into());
        a.set(&key, solved);
        a.delete("s");
    }
    if let Some(n) = n {
        a.set("n", n);
    }
    a.href()
}

/// `application/x-www-form-urlencoded` parser (WHATWG URL §5.1).
pub fn parse_query(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (a, d) = p.split_once('=').unwrap_or((p, ""));
            (percent_decode(a), percent_decode(d))
        })
        .collect()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut v = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => v.push(b' '),
            b'%' if i + 2 < b.len() => match (hex(b[i + 1]), hex(b[i + 2])) {
                (Some(y), Some(d)) => {
                    v.push(y << 4 | d);
                    i += 2;
                }
                _ => v.push(b'%'),
            },
            x => v.push(x),
        }
        i += 1;
    }
    String::from_utf8_lossy(&v).into_owned()
}

fn hex(c: u8) -> Option<u8> {
    (c as char).to_digit(16).map(|d| d as u8)
}

/// `application/x-www-form-urlencoded` encoder (WHATWG URL §5.2).
pub fn encode_query(pairs: &[(String, String)]) -> String {
    let mut s = String::new();
    for (i, (a, d)) in pairs.iter().enumerate() {
        if i > 0 {
            s.push('&');
        }
        encode(a, &mut s);
        s.push('=');
        encode(d, &mut s);
    }
    s
}

fn encode(text: &str, s: &mut String) {
    for &b in text.as_bytes() {
        match b {
            b' ' => s.push('+'),
            b'*' | b'-' | b'.' | b'_' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' => {
                s.push(b as char)
            }
            _ => s.push_str(&format!("%{b:02X}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_and_n() {
        let u = "https://rr1---sn-x.googlevideo.com/videoplayback?expire=17&ei=a%2Cb&n=OLD&sparams=expire,ei,n&mime=audio%2Fwebm&lsig=A%3D%3D";
        let r = rewrite(u, Some(("AB=C/D+E F~", Some("signature"))), Some("NEW"));
        assert_eq!(
            r,
            "https://rr1---sn-x.googlevideo.com/videoplayback?expire=17&ei=a%2Cb&n=NEW&sparams=expire%2Cei%2Cn&mime=audio%2Fwebm&lsig=A%3D%3D&signature=AB%3DC%2FD%2BE+F%7E"
        );
    }

    #[test]
    fn signature_key_fallbacks_and_s_deleted() {
        let u = "https://x/v?s=1&sp=sigx&a=b&s=2#p";
        assert_eq!(
            rewrite(u, Some(("z", None)), None),
            "https://x/v?sp=sigx&a=b&sigx=z#p"
        );
        assert_eq!(
            rewrite("https://x/v?a=b", Some(("z", Some(""))), None),
            "https://x/v?a=b&sig=z"
        );
    }

    #[test]
    fn unchanged_url_returned_as_is() {
        let u = "https://x/v?a=b,c&d";
        assert_eq!(rewrite(u, None, None), u);
    }

    #[test]
    fn set_removes_duplicates_and_parsing() {
        let mut a = Url::parse("https://x/v?n=1&b=2&n=3&&c&d=%ZZ%41+x");
        assert_eq!(a.get("n"), Some("1"));
        assert_eq!(a.get("c"), Some(""));
        assert_eq!(a.get("d"), Some("%ZZA x"));
        a.set("n", "9");
        assert_eq!(a.href(), "https://x/v?n=9&b=2&c=&d=%25ZZA+x");
        let mut b = Url::parse("https://x/v?s=1");
        b.delete("s");
        assert_eq!(b.href(), "https://x/v");
        assert_eq!(percent_decode("%4"), "%4");
        assert_eq!(percent_decode("%C3%BC%"), "ü%");
    }
}
