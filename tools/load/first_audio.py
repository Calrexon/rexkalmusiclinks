"""Time from the play command to the first real audio packet at the listener (fake-discord).

Usage: python tools/load/first_audio.py <driver output (load / load-lavalink)> <fake.jsonl>

The driver's `{"type": "play", "guild", "phase", "t_ms"}` lines and the fake server's
`{"type": "fake-first-audio", "guild", "t_ms"}` lines are matched by guild: for every play command,
the first audio in that guild after the command (and before that guild's next command).
"""
import json
import sys
from collections import defaultdict


def lines(path, kind):
    for s in open(path, encoding='utf-8', errors='replace'):
        i = s.find('{"')
        if i < 0:
            continue
        try:
            v = json.loads(s[i:])
        except json.JSONDecodeError:
            continue
        if v.get('type') == kind:
            yield v


driver, fake = sys.argv[1:3]
plays = defaultdict(list)
for v in lines(driver, 'play'):
    plays[v['guild']].append((v['t_ms'], v['phase']))
audio = defaultdict(list)
for v in lines(fake, 'fake-first-audio'):
    audio[v['guild']].append(v['t_ms'])

result = defaultdict(list)
unmatched = defaultdict(int)
for g, commands in plays.items():
    commands.sort()
    first_audios = sorted(audio.get(g, []))
    for n, (t, phase) in enumerate(commands):
        next_t = commands[n + 1][0] if n + 1 < len(commands) else float('inf')
        first = next((s for s in first_audios if t <= s < next_t), None)
        if first is None:
            unmatched[phase] += 1
        else:
            result[phase].append(first - t)


def pct(v, o):
    return v[min(len(v) - 1, round((len(v) - 1) * o))]


print(f"{'phase':>10} {'plays':>6} {'unmatched':>10} {'p50':>6} {'p90':>6} {'p99':>6} {'max':>7}  (ms)")
for phase in sorted(set(result) | set(unmatched)):
    v = sorted(result[phase])
    if v:
        print(f"{phase:>10} {len(v) + unmatched[phase]:>6} {unmatched[phase]:>10} "
              f"{pct(v, .5):>6} {pct(v, .9):>6} {pct(v, .99):>6} {v[-1]:>7}")
    else:
        print(f"{phase:>10} {unmatched[phase]:>6} {unmatched[phase]:>10}      -")
