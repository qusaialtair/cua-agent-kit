"""Prove synthetic-pen drag cursor restoration and later-move ownership.

The normal row parks the cursor away from a browser right-drag and requires the
strict-background pen stroke to restore it. The ownership row deliberately moves
the cursor mid-stroke to a witness point; the driver must not yank that later
movement back. Both rows fail unless the drag tool itself succeeded.
"""

import argparse
import ctypes, functools, json, sys, threading, time
from ctypes import wintypes
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

EVAL_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(EVAL_DIR))
sys.path.insert(0, str(EVAL_DIR.parent / 'tools'))
from cua_mcp import McpClient, structured, content_text, tool_ok, tool_error_text
from resolve import resolve_driver

parser = argparse.ArgumentParser()
parser.add_argument('--driver', help='path to cua-driver executable (or set CUA_DRIVER)')
args_cli = parser.parse_args()
DRIVER = resolve_driver(args_cli.driver)
root = EVAL_DIR / '.build' / 'pen-drag-fixture'
root.mkdir(parents=True, exist_ok=True)
(root / 'index.html').write_text('''<!doctype html><meta charset="utf-8"><title>pen drag probe</title><style>html,body{margin:0;width:100%;height:100%;background:white}</style><body><div style="padding:20px">pen drag probe</div><script>window.addEventListener('contextmenu',e=>e.preventDefault())</script></body>''', encoding='utf-8')
class Quiet(SimpleHTTPRequestHandler):
    def log_message(self, *args): pass
server = ThreadingHTTPServer(('127.0.0.1', 0), functools.partial(Quiet, directory=str(root)))
threading.Thread(target=server.serve_forever, daemon=True).start()
user32 = ctypes.windll.user32

def get_cursor():
    p = wintypes.POINT()
    if not user32.GetCursorPos(ctypes.byref(p)): raise RuntimeError('GetCursorPos failed')
    return (p.x, p.y)
def set_cursor(pos):
    if not user32.SetCursorPos(int(pos[0]), int(pos[1])): raise RuntimeError('SetCursorPos failed')
def near(a,b,tol=3): return abs(a[0]-b[0]) <= tol and abs(a[1]-b[1]) <= tol

client = McpClient(DRIVER); client.start()
session = 'pen-drag-cursor-probe'
original = get_cursor()
out = {'original_cursor': original}
try:
    prep = client.call('browser_prepare', {'allow_launch': True, 'profile': {'mode': 'isolated_new'}, 'session': session}, timeout=70)
    if not tool_ok(prep): raise RuntimeError('prepare: '+tool_error_text(prep))
    pid = int(structured(prep).get('prepared_pid') or 0)
    deadline = time.time()+8; win=None
    while time.time()<deadline and win is None:
        wins = structured(client.call('list_windows', {'pid': pid}, timeout=10)).get('windows') or []
        win = wins[0] if wins else None
        if win is None: time.sleep(.25)
    if win is None: raise RuntimeError('browser window not found')
    wid = int(win['window_id'])
    bind = client.call('get_browser_state', {'pid': pid, 'window_id': wid, 'session': session}, timeout=30)
    if not tool_ok(bind): raise RuntimeError('bind: '+tool_error_text(bind))
    bs = structured(bind); target=str(bs.get('target_id') or ''); tabs=bs.get('tabs') or []; tab=str((tabs[0] or {}).get('tab_id') or '') if tabs else ''
    nav = client.call('browser_navigate', {'target_id': target, 'tab_id': tab, 'url': f'http://127.0.0.1:{server.server_address[1]}/index.html', 'session': session}, timeout=30)
    if not tool_ok(nav): raise RuntimeError('navigate: '+tool_error_text(nav))
    frame = client.call('set_window_frame', {'pid':pid,'window_id':wid,'x':80.0,'y':80.0,'width':900.0,'height':650.0}, timeout=10)
    if not tool_ok(frame): raise RuntimeError('frame: '+tool_error_text(frame))
    front = client.call('bring_to_front', {'pid':pid,'window_id':wid}, timeout=10)
    if not tool_ok(front): raise RuntimeError('front: '+tool_error_text(front))
    time.sleep(1.0)
    shot = client.call('get_window_state', {'pid':pid,'window_id':wid,'include_accessibility_tree':False,'include_screenshot':True,'format':'png','session':session}, timeout=15)
    if not tool_ok(shot): raise RuntimeError('screenshot context: '+tool_error_text(shot))
    sw, sh = user32.GetSystemMetrics(0), user32.GetSystemMetrics(1)
    initial = (sw-80, sh-80)
    witness = (sw-80, 80)
    strokes = [[{'x':140,'y':250},{'x':420,'y':250}]]
    args = {'pid':pid,'window_id':wid,'strokes':strokes,'duration_ms':650,'steps':70,'button':'right','session':session}

    set_cursor(initial); time.sleep(.05)
    before = get_cursor()
    res = client.call('drag', args, timeout=15)
    normal_final = get_cursor()
    text = content_text(res)
    out['normal']={'ok':tool_ok(res),'before':before,'final':normal_final,'restored':near(normal_final,before),'text':text.splitlines()[0] if text else '', 'error':tool_error_text(res) if not tool_ok(res) else ''}

    holder={}
    def invoke(): holder['res']=client.call('drag', args, timeout=15)
    set_cursor(initial); time.sleep(.05)
    before2=get_cursor()
    t=threading.Thread(target=invoke); t.start(); time.sleep(.16); set_cursor(witness); t.join()
    final2=get_cursor()
    res2=holder.get('res',{})
    out['ownership']={'ok':tool_ok(res2),'before':before2,'witness':witness,'final':final2,'left_at_witness':near(final2,witness),'returned_to_before':near(final2,before2),'text':content_text(res2).splitlines()[0] if content_text(res2) else '', 'error':tool_error_text(res2) if not tool_ok(res2) else ''}
finally:
    try: client.call('end_session', {'session':session}, timeout=10)
    except Exception: pass
    try: client.close()
    except Exception: pass
    server.shutdown(); server.server_close()
    try: set_cursor(original)
    except Exception: pass
print(json.dumps(out, indent=2))
if not out.get('normal',{}).get('ok'): raise SystemExit('normal pen drag did not execute')
if not out.get('ownership',{}).get('ok'): raise SystemExit('ownership pen drag did not execute')
if not out.get('normal',{}).get('restored'): raise SystemExit('normal pen drag cursor was not restored')
if not out.get('ownership',{}).get('left_at_witness'): raise SystemExit('later cursor movement was not preserved')
