#!/usr/bin/env python3
"""Persistent-agent OCR reaction benchmark for realtime-cua.

Unlike click_benchmark.py, this harness keeps one rtd process, one capture
stream, one Vision warmup, and one input lane alive across all samples. Use it
with fixtures/click-target-cycle.html, which repeatedly hides and shows the
small TARGET control.
"""
import argparse,json,math,subprocess,sys,time
from pathlib import Path

ROOT=Path(__file__).resolve().parents[1]
RTD=ROOT/'target/release/rtd'

def latency_stats(values):
    if not values:
        return None
    values=sorted(float(v) for v in values)
    def percentile(q):
        if len(values)==1: return values[0]
        rank=q*(len(values)-1)
        lo=int(rank); hi=max(lo,int(rank+0.999999999))
        if lo==hi: return values[lo]
        weight=rank-lo
        return values[lo]*(1-weight)+values[hi]*weight
    return {
        'count':len(values),
        'min_ms':values[0],
        'p50_ms':percentile(.5),
        'p95_ms':percentile(.95),
        'max_ms':values[-1],
        'mean_ms':sum(values)/len(values),
    }

def main():
    ap=argparse.ArgumentParser()
    ap.add_argument('--app',default='Google Chrome')
    ap.add_argument('--window-id',type=int,required=True)
    ap.add_argument('--instruction',default='Click the red TARGET button once.')
    ap.add_argument('--iterations',type=int,default=8,help='measured samples after warmup')
    ap.add_argument('--warmups',type=int,default=1,help='initial clicked appearances used to warm input/OCR but excluded from measured stats')
    ap.add_argument('--timeout-seconds',type=int,default=45)
    ap.add_argument('--capture-width',type=int,default=1024)
    ap.add_argument('--capture-fps',type=int,default=60)
    ap.add_argument('--click-delivery',default='direct-background',choices=['driver-background','direct-foreground','direct-background'])
    ap.add_argument('--input-profile',default='turbo',choices=['reliable','fast','turbo','traceable'])
    ap.add_argument('--input-settle-ms',type=int)
    ap.add_argument('--input-dwell-ms',type=int)
    ap.add_argument('--telemetry',default='/tmp/rt-persistent-react.jsonl')
    ap.add_argument('--json-out',default=str(ROOT/'bench/results/persistent-ocr-react.json'))
    args=ap.parse_args()

    telemetry=Path(args.telemetry)
    telemetry.parent.mkdir(parents=True,exist_ok=True)
    try: telemetry.unlink()
    except FileNotFoundError: pass
    cmd=[
        str(RTD),'ocr-react-probe',
        '--instruction',args.instruction,
        '--app',args.app,
        '--window-id',str(args.window_id),
        '--iterations',str(args.iterations+args.warmups),
        '--timeout-seconds',str(args.timeout_seconds),
        '--capture-width',str(args.capture_width),
        '--capture-fps',str(args.capture_fps),
        '--click-delivery',args.click_delivery,
        '--input-profile',args.input_profile,
        '--telemetry-jsonl',str(telemetry),
    ]
    if args.input_settle_ms is not None: cmd.extend(['--input-settle-ms',str(args.input_settle_ms)])
    if args.input_dwell_ms is not None: cmd.extend(['--input-dwell-ms',str(args.input_dwell_ms)])
    started=time.time()
    proc=subprocess.run(cmd,text=True,capture_output=True,timeout=args.timeout_seconds+15)
    events=[]
    if telemetry.exists():
        for line in telemetry.read_text().splitlines():
            try: events.append(json.loads(line))
            except json.JSONDecodeError: pass
    all_clicks=[event for event in events if event.get('event')=='react_click']
    clicks=[event for event in all_clicks if int(event.get('sample') or 0)>args.warmups]
    summary=next((event for event in reversed(events) if event.get('event')=='react_probe_summary'),{})
    measured={
        'samples':len(clicks),
        'warmups':len(all_clicks)-len(clicks),
        'verified_count':sum(1 for event in clicks if event.get('verified')),
        'vision_to_click':latency_stats([event['vision_to_click_ms'] for event in clicks if 'vision_to_click_ms' in event]),
        'shown_to_effect':latency_stats([event['shown_to_effect_ms'] for event in clicks if isinstance(event.get('shown_to_effect_ms'),(int,float))]),
        'dispatch':latency_stats([event['dispatch_ms'] for event in clicks if isinstance(event.get('dispatch_ms'),(int,float))]),
    }
    result={
        'config':{
            'app':args.app,
            'window_id':args.window_id,
            'iterations':args.iterations,
            'warmups':args.warmups,
            'capture_width':args.capture_width,
            'capture_fps':args.capture_fps,
            'click_delivery':args.click_delivery,
            'input_profile':args.input_profile,
        },
        'process_rc':proc.returncode,
        'wall_time_ms':round((time.time()-started)*1000,3),
        'clicks':clicks,
        'all_clicks':all_clicks,
        'summary':summary,
        'measured':measured,
        'stdout_tail':proc.stdout[-12000:],
        'stderr_tail':proc.stderr[-4000:],
    }
    out=Path(args.json_out)
    out.parent.mkdir(parents=True,exist_ok=True)
    out.write_text(json.dumps(result,indent=2,sort_keys=True))
    print(json.dumps({
        'rc':proc.returncode,
        'verified':measured.get('verified_count'),
        'samples':measured.get('samples'),
        'warmups':measured.get('warmups'),
        'vision_to_click':measured.get('vision_to_click'),
        'shown_to_effect':measured.get('shown_to_effect'),
        'dispatch':measured.get('dispatch'),
        'json_out':str(out),
    },indent=2,sort_keys=True))
    return proc.returncode

if __name__=='__main__':
    sys.exit(main())
