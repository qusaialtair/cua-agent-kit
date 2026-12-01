import argparse, json, os, threading, urllib.request
from PySide6.QtCore import QRect, Qt, QTimer
from PySide6.QtGui import QColor, QPainter, QPen
from PySide6.QtWidgets import QApplication, QWidget

CARDS = {
    "save": (QRect(72, 132, 204, 178), "#e85d3f"),
    "send": (QRect(292, 132, 204, 178), "#1e8b99"),
    "cancel": (QRect(512, 132, 204, 178), "#6f8f3d"),
}

class VisualCanvas(QWidget):
    def __init__(self, journal_url):
        super().__init__()
        self.journal_url = journal_url
        self.selected = None
        self.action_count = 0
        self.last_button = None
        self.double_count = 0
        self.right_count = 0
        self.setFixedSize(760, 460)

    def paintEvent(self, _event):
        p = QPainter(self)
        p.fillRect(self.rect(), QColor("#f3ead7"))
        for name, (rect, color) in CARDS.items():
            p.setPen(QPen(QColor("#172b36"), 7 if self.selected == name else 2))
            p.setBrush(QColor(color))
            p.drawRect(rect)
            p.drawText(rect, Qt.AlignmentFlag.AlignCenter, name.upper())
        p.setPen(QColor("#172b36"))
        p.drawText(QRect(220, 370, 320, 52), Qt.AlignmentFlag.AlignCenter, f"selected={self.selected or 'none'} count={self.action_count}")
        p.end()

    def mousePressEvent(self, event):
        button = None
        if event.button() == Qt.MouseButton.LeftButton:
            button = "left"
        elif event.button() == Qt.MouseButton.RightButton:
            button = "right"
        if button is not None:
            pos = event.position().toPoint()
            for name, (rect, _color) in CARDS.items():
                if rect.contains(pos):
                    self.selected = name
                    self.action_count += 1
                    self.last_button = button
                    if button == "right":
                        self.right_count += 1
                    self.update()
                    self.post_oracle()
                    break

    def mouseDoubleClickEvent(self, event):
        if event.button() == Qt.MouseButton.LeftButton:
            pos = event.position().toPoint()
            if any(rect.contains(pos) for rect, _color in CARDS.values()):
                self.double_count += 1
                self.post_oracle()

    def oracle(self, ready=True):
        return {"fixture": "qt-visual-canvas/v1", "pid": os.getpid(), "ready": ready, "selected": self.selected, "action_count": self.action_count, "last_button": self.last_button, "double_count": self.double_count, "right_count": self.right_count}

    def post_oracle(self):
        data = json.dumps(self.oracle()).encode()
        def send():
            try:
                urllib.request.urlopen(urllib.request.Request(self.journal_url, data=data), timeout=2).read()
            except Exception:
                pass
        threading.Thread(target=send, daemon=True).start()

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--journal-url", required=True)
    ap.add_argument("--title", required=True)
    args = ap.parse_args()
    app = QApplication([])
    win = VisualCanvas(args.journal_url)
    win.setWindowTitle(args.title)
    win.show()
    QTimer.singleShot(350, win.post_oracle)
    return app.exec()

if __name__ == "__main__":
    raise SystemExit(main())
