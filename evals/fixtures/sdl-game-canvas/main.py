import argparse, json, os, threading, time, urllib.request

# Force the accelerated D3D11 SDL render driver on the Windows matrix host.
os.environ.setdefault("SDL_RENDER_DRIVER", "direct3d11")
# Keep the oracle coordinate space physical-pixel identical on high-DPI
# Windows hosts. DPI-unaware virtualisation instead scales mouse events away
# from the accelerated renderer coordinate space.
os.environ.setdefault("SDL_WINDOWS_DPI_AWARENESS", "permonitorv2")
os.environ.setdefault("SDL_WINDOWS_DPI_SCALING", "0")

import pygame
from pygame._sdl2.video import Renderer, Window

CARDS = {
    "save": (pygame.Rect(72, 132, 204, 178), (232, 93, 63)),
    "send": (pygame.Rect(292, 132, 204, 178), (30, 139, 153)),
    "cancel": (pygame.Rect(512, 132, 204, 178), (111, 143, 61)),
}

def post(url, payload):
    data = json.dumps(payload).encode()
    def send():
        try:
            urllib.request.urlopen(urllib.request.Request(url, data=data), timeout=2).read()
        except Exception:
            pass
    threading.Thread(target=send, daemon=True).start()

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--journal-url", required=True)
    ap.add_argument("--title", required=True)
    args = ap.parse_args()
    pygame.init()
    window = Window(args.title, size=(760, 460))
    renderer = Renderer(window, accelerated=True, vsync=True)
    selected = None
    action_count = 0
    last_event_pos = None
    ready_sent = False

    def oracle(ready=True):
        return {"fixture": "sdl-game-canvas/v1", "pid": os.getpid(), "ready": ready, "render_driver": "direct3d11", "selected": selected, "action_count": action_count, "last_event_pos": last_event_pos}

    running = True
    while running:
        for event in pygame.event.get():
            if event.type == pygame.QUIT:
                running = False
            elif event.type == pygame.MOUSEBUTTONDOWN and event.button == 1:
                last_event_pos = list(event.pos)
                for name, (rect, _color) in CARDS.items():
                    if rect.collidepoint(event.pos):
                        selected = name
                        action_count += 1
                        post(args.journal_url, oracle())
                        break

        renderer.draw_color = (243, 234, 215, 255)
        renderer.clear()
        for name, (rect, color) in CARDS.items():
            renderer.draw_color = (*color, 255)
            renderer.fill_rect(rect)
            if selected == name:
                renderer.draw_color = (255, 226, 77, 255)
                renderer.fill_rect(pygame.Rect(rect.x + 12, rect.bottom - 24, rect.width - 24, 12))
        renderer.draw_color = (255, 226, 77, 255) if selected else (90, 98, 105, 255)
        renderer.fill_rect(pygame.Rect(220, 370, 320, 52))
        renderer.present()
        if not ready_sent:
            ready_sent = True
            post(args.journal_url, oracle())
        time.sleep(1 / 60)

    pygame.quit()
    return 0

if __name__ == "__main__":
    raise SystemExit(main())
