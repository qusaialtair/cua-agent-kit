#!/usr/bin/env python3
"""Controlled click-latency harness for realtime-cua.

Python is used only as offline orchestration. The measured hot path is the Rust
`rtd` process: capture, JPEG encode, llama.cpp planning, freshness checks, and
macOS input dispatch.
"""
import argparse,base64,json,os,re,socket,statistics,subprocess,sys,time,urllib.request
from pathlib import Path

ROOT=Path(__file__).resolve().parents[1]
RTD=ROOT/'target/release/rtd'
SOCKET=Path.home()/'Library/Caches/cua-driver-local/cua-driver-local.sock'
SERVER=Path('/opt/homebrew/opt/ollama/libexec/lib/ollama/llama-server')

def call(name,args):
    s=socket.socket(socket.AF_UNIX); s.connect(str(SOCKET))
    s.sendall((json.dumps({'method':'call','name':name,'args':args})+'\n').encode())
    data=json.loads(s.makefile().readline()); s.close(); return data

def healthy(url):
    try:
        return json.loads(urllib.request.urlopen(url.rstrip('/')+'/health',timeout=1).read()).get('status')=='ok'
    except Exception:
        return False

def resolve_ollama_gguf(model):
    root=Path.home()/'.ollama/models'
    repo,tag=(model.split(':',1)+['latest'])[:2] if ':' in model else (model,'latest')
    manifest=root/'manifests/registry.ollama.ai'/repo/tag if '/' in repo else root/'manifests/registry.ollama.ai/library'/repo/tag
    data=json.loads(manifest.read_text())
    blobs={}
    for layer in data['layers']:
        kind=layer['mediaType']
        if kind in ('application/vnd.ollama.image.model','application/vnd.ollama.image.projector'):
            blobs[kind]=root/'blobs'/layer['digest'].replace(':','-')
    return blobs['application/vnd.ollama.image.model'],blobs['application/vnd.ollama.image.projector']

def ensure_server(args):
    if healthy(args.llama_url):
        return None
    if args.model_path or args.mmproj_path:
        if not (args.model_path and args.mmproj_path):
            raise RuntimeError('--model-path and --mmproj-path must be supplied together')
        model,mmproj=Path(args.model_path),Path(args.mmproj_path)
    else:
        model,mmproj=resolve_ollama_gguf(args.model)
    port=args.llama_url.rstrip('/').rsplit(':',1)[1]
    log=open('/tmp/rt-cua-bench-llama.log','wb')
    cmd=[str(SERVER),'--model',str(model),'--mmproj',str(mmproj),'--port',port,'--host','127.0.0.1','--no-webui','--offline','-c','8192','-np','1']
    if 'deixis' not in args.model.lower() and 'deixis' not in str(model).lower():
        cmd.extend(['--no-jinja','--chat-template','chatml'])
    cmd.extend(['--reasoning','off','--image-min-tokens',str(args.image_min),'--image-max-tokens',str(args.image_max),'--cache-type-k','q8_0','--cache-type-v','q8_0','--flash-attn','on','-b','1024','-ub','1024'])
    proc=subprocess.Popen(cmd,stdout=log,stderr=subprocess.STDOUT)
    deadline=time.time()+25
    while time.time()<deadline:
        if healthy(args.llama_url): return proc
        if proc.poll() is not None: raise RuntimeError('llama-server exited; see /tmp/rt-cua-bench-llama.log')
        time.sleep(.1)
    proc.terminate(); raise RuntimeError('llama-server did not become healthy')

def window(args):
    r=call('list_windows',{'on_screen_only':True,'app':args.app})
    for w in r.get('result',{}).get('structuredContent',{}).get('windows',[]):
        if w.get('window_id')==args.window_id:
            return w
    raise RuntimeError(f'window {args.window_id} not found for {args.app}')

def reset_fixture(args):
    w=window(args)
    call('hotkey',{'pid':w['pid'],'window_id':args.window_id,'keys':['cmd','r'],'delivery_mode':'foreground'})
    deadline=time.time()+2.5
    while time.time()<deadline:
        time.sleep(.15)
        try:
            if window(args).get('title','').startswith('rt-cua-target-'):
                return True
        except Exception:
            pass
    return False

def target_geometry(args):
    w=window(args)
    r=call('get_window_state',{'pid':w['pid'],'window_id':args.window_id,'include_accessibility_tree':True,'include_screenshot':False,'tree_format':'elements','max_elements':250})
    elements=r.get('result',{}).get('structuredContent',{}).get('elements',[])
    for e in elements:
        if e.get('label')=='TARGET' or e.get('title')=='TARGET':
            frame=e.get('frame') or {}
            cx=frame.get('x',0)+frame.get('w',frame.get('width',0))/2
            cy=frame.get('y',0)+frame.get('h',frame.get('height',0))/2
            bounds=w['bounds']
            return {'frame':frame,'center_norm':[(cx-bounds['x'])/bounds['width'],(cy-bounds['y'])/bounds['height']]}
    return None

def clicked(args):
    deadline=time.time()+1.5
    while time.time()<deadline:
        time.sleep(.12)
        try:
            if window(args).get('title')=='rt-cua-clicked':
                return True
        except Exception:
            pass
    return False

def percentile(vals,q):
    if not vals: return None
    vals=sorted(vals)
    rank=(len(vals)-1)*q; lo=int(rank); hi=min(lo+1,len(vals)-1); frac=rank-lo
    return vals[lo]*(1-frac)+vals[hi]*frac

def stats(vals):
    return {'count':len(vals),'mean':round(statistics.mean(vals),1),'p50':round(percentile(vals,.5),1),'p95':round(percentile(vals,.95),1),'min':round(min(vals),1),'max':round(max(vals),1)} if vals else {'count':0}

def main():
    ap=argparse.ArgumentParser()
    ap.add_argument('--app',default='Safari')
    ap.add_argument('--window-id',type=int,required=True)
    ap.add_argument('--iterations',type=int,default=5)
    ap.add_argument('--warmups',type=int,default=1)
    ap.add_argument('--click-delivery',default='direct-background',choices=['direct-background','direct-foreground','driver-background'])
    ap.add_argument('--capture-width',type=int,default=1024)
    ap.add_argument('--perception-mode',default='auto',choices=['auto','accessibility','vision'])
    ap.add_argument('--model',default='qwen3-vl:2b-instruct')
    ap.add_argument('--model-path')
    ap.add_argument('--mmproj-path')
    ap.add_argument('--llama-url',default='http://127.0.0.1:11500')
    ap.add_argument('--image-min',type=int,default=512)
    ap.add_argument('--image-max',type=int,default=512)
    ap.add_argument('--json-out')
    ap.add_argument('--annotate-target',action='store_true',help='read the controlled TARGET geometry before launch for accuracy analysis (this pre-warms the AX path)')
    args=ap.parse_args()
    if not RTD.exists(): raise SystemExit(f'{RTD} does not exist; run cargo build --release --workspace')
    server=ensure_server(args) if args.perception_mode=='vision' else None
    rows=[]
    try:
        for i in range(1,args.iterations+args.warmups+1):
            if not reset_fixture(args):
                raise RuntimeError('controlled fixture did not reset to rt-cua-target')
            target_info=target_geometry(args) if args.annotate_target else None
            started=time.time()
            cmd=[str(RTD),'run','Click the red TARGET button once.','--app',args.app,'--window-id',str(args.window_id),'--max-steps','1','--click-delivery',args.click_delivery,'--capture-width',str(args.capture_width),'--perception-mode',args.perception_mode,'--model',args.model,'--llama-url',args.llama_url,'--llama-image-min-tokens',str(args.image_min),'--llama-image-max-tokens',str(args.image_max)]
            if args.model_path:
                cmd.extend(['--llama-model-path',args.model_path,'--llama-mmproj-path',args.mmproj_path])
            proc=subprocess.run(cmd,capture_output=True,text=True,timeout=90)
            wall=(time.time()-started)*1000
            out=proc.stdout+proc.stderr
            if proc.returncode!=0:
                raise RuntimeError('rtd failed:\n'+out)
            step=re.search(r'encode ([0-9.]+) ms, planner time-to-action ([0-9.]+) ms',out)
            dispatch=re.search(r'dispatch Some\(([0-9.]+)\) ms',out)
            final=re.search(r'server total Some\(([0-9.]+)\) ms, eval tokens Some\((\d+)\)',out)
            planner_raw=re.search(r'^planner raw: (.*)$',out,re.MULTILINE)
            planner_action=re.search(r'^planner action: (.*)$',out,re.MULTILINE)
            execution=re.search(r'^execution: (.*)$',out,re.MULTILINE)
            verified=clicked(args)
            planner_raw_value=planner_raw.group(1) if planner_raw else None
            planner_action_value=planner_action.group(1) if planner_action else None
            execution_value=execution.group(1) if execution else None
            if not step:
                row={'iteration':i,'encode_ms':None,'planner_ms':None,'dispatch_ms':None,'perceive_to_click_ms':None,'server_total_ms':None,'eval_tokens':None,'verified_effect':verified,'process_wall_ms':wall,'planner_raw':planner_raw_value,'planner_action':planner_action_value,'execution':execution_value,'target':target_info,'error':'no planner step parsed','output_tail':out[-1200:]}
                rows.append(row)
                print(('warmup' if i<=args.warmups else 'sample')+f' {i}: no planner step parsed, verified={verified}')
                continue
            encode_ms=float(step.group(1)); planner_ms=float(step.group(2))
            dispatch_ms=float(dispatch.group(1)) if dispatch else None
            perceive_ms=encode_ms+planner_ms+dispatch_ms if dispatch_ms is not None else None
            row={'iteration':i,'encode_ms':encode_ms,'planner_ms':planner_ms,'dispatch_ms':dispatch_ms,'perceive_to_click_ms':perceive_ms,'server_total_ms':float(final.group(1)) if final else None,'eval_tokens':int(final.group(2)) if final else None,'verified_effect':verified,'process_wall_ms':wall,'planner_raw':planner_raw_value,'planner_action':planner_action_value,'execution':execution_value,'target':target_info,'error':None if dispatch else 'no dispatch parsed'}
            rows.append(row)
            label='warmup' if i<=args.warmups else 'sample'
            if perceive_ms is None:
                print(f'{label} {i}: planner {planner_ms:.1f} ms, no dispatch, verified={verified}')
            else:
                print(f"{label} {i}: perceive-to-click {perceive_ms:.1f} ms (encode {encode_ms:.1f}, planner {planner_ms:.1f}, dispatch {dispatch_ms:.1f}), verified={verified}")
    finally:
        if server is not None:
            server.terminate()
    samples=rows[args.warmups:]
    result={'config':vars(args),'samples':rows,'verified_count':sum(1 for r in samples if r['verified_effect']),'no_dispatch_count':sum(1 for r in samples if r.get('error')),'perceive_to_click_ms':stats([r['perceive_to_click_ms'] for r in samples if r['perceive_to_click_ms'] is not None]),'encode_ms':stats([r['encode_ms'] for r in samples if r['encode_ms'] is not None]),'planner_ms':stats([r['planner_ms'] for r in samples if r['planner_ms'] is not None]),'dispatch_ms':stats([r['dispatch_ms'] for r in samples if r['dispatch_ms'] is not None]),'eval_tokens':stats([float(r['eval_tokens']) for r in samples if r['eval_tokens'] is not None])}
    print(json.dumps(result,indent=2))
    if args.json_out:
        Path(args.json_out).write_text(json.dumps(result,indent=2))

if __name__=='__main__':
    main()
