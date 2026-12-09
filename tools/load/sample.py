"""Linux counterpart of sample.ps1: every N seconds, CPU (cores), thread count and resident memory
of the load-test processes, as CSV (`t,role,pid,cpu_cores,threads,ws_mb`) for analyze.py.

Usage: python3 tools/load/sample.py --output sample.csv [--seconds 2]

Reads /proc (Linux only). Roles match sample.ps1: lavalink (Lavalink.jar), load (`rl-tools load`),
fake (`rl-tools fake-discord`), serve (`rl-tools serve`), other.
"""
import argparse
import os
import time

TICK = os.sysconf("SC_CLK_TCK")
PAGE = os.sysconf("SC_PAGE_SIZE")


def role(cmd):
    if "Lavalink.jar" in cmd:
        return "lavalink"
    if " load" in cmd:
        return "load"
    if "fake-discord" in cmd:
        return "fake"
    if " serve" in cmd:
        return "serve"
    return "other"


def processes():
    for pid in os.listdir("/proc"):
        if not pid.isdigit():
            continue
        try:
            with open(f"/proc/{pid}/cmdline", "rb") as f:
                cmd = f.read().replace(b"\0", b" ").decode(errors="replace").strip()
            if not ("rl-tools" in cmd or "Lavalink.jar" in cmd):
                continue
            with open(f"/proc/{pid}/stat") as f:
                fields = f.read().rsplit(")", 1)[1].split()
            cpu = (int(fields[11]) + int(fields[12])) / TICK
            threads = int(fields[17])
            rss = int(fields[21]) * PAGE
            yield int(pid), role(cmd), cpu, threads, rss
        except (FileNotFoundError, ProcessLookupError, IndexError, ValueError):
            continue


def main():
    a = argparse.ArgumentParser()
    a.add_argument("--output", required=True)
    a.add_argument("--seconds", type=float, default=2.0)
    o = a.parse_args()
    previous = {}
    with open(o.output, "w", encoding="utf-8") as out:
        out.write("t,role,pid,cpu_cores,threads,ws_mb\n")
        while True:
            t = time.time()
            for pid, r, cpu, threads, rss in processes():
                use = 0.0
                if pid in previous:
                    pt, pcpu = previous[pid]
                    use = (cpu - pcpu) / max(t - pt, 1e-6)
                previous[pid] = (t, cpu)
                out.write(f"{int(t * 1000)},{r},{pid},{use:.2f},{threads},{rss // (1024 * 1024)}\n")
            out.flush()
            time.sleep(o.seconds)


if __name__ == "__main__":
    main()
