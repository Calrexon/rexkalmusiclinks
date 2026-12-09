"""Combines the load test stages with the data of the fake server and the sampler.

Usage: python tools/load/analyze.py <load log> <load.jsonl> <fake.jsonl> <sample.csv> [warmup_s] [engine_role: load|lavalink]
(If the `load` log and the JSON lines are in the same stdout file, the first two arguments are the same file.)
"""
import csv, json, re, sys
from datetime import datetime, timezone

load_txt, load_jsonl, fake_jsonl, sample_csv = sys.argv[1:5]
warmup = int(sys.argv[5]) if len(sys.argv) > 5 else 10
engine_role = sys.argv[6] if len(sys.argv) > 6 else 'load'
ansi = re.compile(r'\x1b\[[0-9;]*m')

def timestamp(line):
    t = line.split()[0]
    return datetime.strptime(t[:26], '%Y-%m-%dT%H:%M:%S.%f').replace(tzinfo=timezone.utc).timestamp() * 1000

ready, result = [], []
for s in open(load_txt, encoding='utf-8'):
    s = ansi.sub('', s)
    if 'stage ready' in s:
        ready.append(timestamp(s))
    elif 'stage result' in s:
        result.append(timestamp(s))
stages = [json.loads(s) for s in open(load_jsonl, encoding='utf-8') if s.startswith('{')]
fake = [json.loads(s) for s in open(fake_jsonl, encoding='utf-8') if s.startswith('{')]
sample = list(csv.DictReader(open(sample_csv, encoding='utf-8-sig')))

print(f"{'players':>7} | {'eng cores':>9} {'system%':>7} {'memory':>7} | {'received/expected':>17} {'lost':>5} {'>40ms':>6} "
      f"{'p99':>4} {'p99.9':>5} {'longest':>8} {'undecrypt.':>10} | {'fake cores':>10} {'serve cores':>11} {'threads':>7} | {'1st audio p99':>13}")
for k, start, end in zip(stages, ready, result):
    b, e = start + warmup * 1000, end
    p = [x for x in fake if x.get('type') == 'fake-second' and b <= x['t_ms'] <= e]
    received = sum(x['packets'] for x in p)
    expected = sum(x['expected'] for x in p)
    o = [x for x in sample if b <= float(x['t']) <= e]
    def avg(role, field):
        v = [float(x[field]) for x in o if x['role'] == role]
        return sum(v) / len(v) if v else float('nan')
    def peak(role, field):
        v = [float(x[field]) for x in o if x['role'] == role]
        return max(v) if v else float('nan')
    print(f"{k['players']:>7} | {k['process_cores_avg']:>9.2f} {k['system_percent_avg']:>7.1f} {k['memory_mb_peak']:>5}MB | "
          f"{received / max(expected, 1):>17.4f} {sum(x['lost'] for x in p):>5} {sum(x['long_gaps'] for x in p):>6} "
          f"{max((x['p99_ms'] for x in p), default=0):>4} {max((x['p999_ms'] for x in p), default=0):>5} "
          f"{max((x['max_ms'] for x in p), default=0):>6.1f}ms {sum(x['undecryptable'] for x in p):>10} | "
          f"{avg('fake', 'cpu_cores'):>10.2f} {avg('serve', 'cpu_cores'):>11.2f} {peak(engine_role, 'threads'):>7.0f} | "
          f"{k['first_audio_ms_p99']:>11}ms")
