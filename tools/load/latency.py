"""Command to listener: how long each command takes to be heard.

Usage: python tools/load/latency.py <latency output> <fake.jsonl>

Matches `rl-tools latency`'s `{"type": "cmd", "guild", "name", "t_ms"}` lines with fake-discord
`--index`'s `{"type": "probe", "guild", "t_ms", "state", "pos_ms"}` lines: for every command, the
first probe of that guild after it (and before the guild's next command) that shows it was heard.
"""
import json
import sys
from collections import defaultdict


def lines(path, kind):
    for s in open(path, encoding='utf-8-sig', errors='replace'):
        i = s.find('{"')
        if i != 0:
            continue
        try:
            v = json.loads(s)
        except json.JSONDecodeError:
            continue
        if v.get('type') == kind:
            yield v


def near(pos, target):
    return pos is not None and abs(pos - target) <= 1000


HEARD = {
    # (`--nightcore`: the track is never heard as the source.)
    'start': lambda p: (p['state'] == 'source' and near(p['pos_ms'], 10_000))
    or p['state'] == 'modified',
    'mute': lambda p: p['state'] == 'quiet',
    'unmute': lambda p: p['state'] == 'modified',
    'seek': lambda p: p['state'] == 'source' and near(p['pos_ms'], 60_000),
    'pause': lambda p: p['state'] == 'silence',
    'resume': lambda p: p['state'] == 'source',
    'volume': lambda p: p['state'] == 'modified',
    'volume100': lambda p: p['state'] == 'source',
    'filter': lambda p: p['state'] == 'modified',
    'filteroff': lambda p: p['state'] == 'source',
    'skip': lambda p: p['state'] == 'source' and near(p['pos_ms'], 30_000),
    'stop': lambda p: p['state'] == 'silence',
    # (`--early`: right after a track change.)
    'early-volume': lambda p: p['state'] == 'modified',
    'early-pause': lambda p: p['state'] == 'silence',
}

driver, fake = sys.argv[1:3]
cmds = defaultdict(list)
for v in lines(driver, 'cmd'):
    cmds[v['guild']].append((v['t_ms'], v['name']))
probes = defaultdict(list)
for v in lines(fake, 'probe'):
    probes[v['guild']].append(v)

result = defaultdict(list)
missed = defaultdict(int)
for g, cs in cmds.items():
    cs.sort()
    ps = sorted(probes.get(g, []), key=lambda p: p['t_ms'])
    for n, (t, name) in enumerate(cs):
        end = cs[n + 1][0] if n + 1 < len(cs) else float('inf')
        hit = next((p for p in ps if t <= p['t_ms'] < end and HEARD[name](p)), None)
        if hit is None:
            missed[name] += 1
        else:
            result[name].append(hit['t_ms'] - t)


def pct(v, o):
    return v[min(len(v) - 1, round((len(v) - 1) * o))]


print(f"{'command':>10} {'n':>4} {'missed':>6} {'p50':>6} {'p90':>6} {'max':>6}  (ms)")
for name in HEARD:
    v = sorted(result[name])
    if v:
        print(f"{name:>10} {len(v):>4} {missed[name]:>6} {pct(v, .5):>6} {pct(v, .9):>6} {v[-1]:>6}")
    elif missed[name]:
        print(f"{name:>10} {0:>4} {missed[name]:>6}      -")
