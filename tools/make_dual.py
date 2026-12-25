"""A second display for the pretend desktop: Notepad opens there. Writes the extra pictures and dual.json next to sim.json.

Run make_sim.py first. Needs the same Python as make_sim.py. Usage: python make_dual.py
"""
import json

from playwright.sync_api import sync_playwright

import make_sim as m

SECOND_X = 1920
TASK = f"""<div class=task><span class=i>{m.START_ICON}</span><span class=i>🔍</span><span class=i>📝</span><div class=clock>15:21<br>2026/12/21 星期一</div></div>"""
MENU = "".join(f"<div style='padding:7px 18px'>{x}</div>" for x in ["新建标签页", "新建窗口", "打开…", "保存", "另存为…", "打印…", "退出"])


def notepad(menu):
    drop = f"<div style='position:absolute;left:4px;top:62px;width:220px;background:#fff;border:1px solid #bbb;box-shadow:0 6px 16px #0004;border-radius:6px'>{MENU}</div>" if menu else ""
    return f"""<div class=win style='left:420px;top:160px;width:1080px;height:720px'><div class=bar><span>无标题 - 记事本</span><span><span>—</span><span>▢</span><span>✕</span></span></div>
<div style='padding:6px 12px;border-bottom:1px solid #ddd'><span data-t=file style='padding:2px 6px'>文件</span> &nbsp; 编辑 &nbsp; 查看</div>
<div style='height:620px;padding:12px;font-size:16px'><span style='border-left:1px solid #000'>&nbsp;</span></div>{drop}</div>{TASK}"""


PAGES = dict(second=TASK, notepad2=notepad(False), notepad2_menu=notepad(True))


def main():
    box = {}
    with sync_playwright() as p:
        b = p.chromium.launch(channel="msedge", headless=True)
        pg = b.new_page(viewport=dict(width=1920, height=1080), device_scale_factor=1)
        for name, body in PAGES.items():
            pg.set_content(f"<!doctype html><meta charset=utf-8><style>{m.CSS}</style><body>{body}</body>")
            pg.screenshot(path=str(m.OUT / f"{name}.png"))
            box[name] = {k: v for k, v in pg.evaluate("()=>[...document.querySelectorAll('[data-t]')].map(e=>{const r=e.getBoundingClientRect();return [e.dataset.t,[r.x,r.y,r.right,r.bottom]]})")}
        b.close()
    sim = json.loads((m.OUT / "sim.json").read_text(encoding="utf8"))
    states = sim["states"]
    # every way that opened Notepad now opens it on the second display
    for s in states.values():
        for r in s.get("on", []):
            if r["to"] == "notepad":
                r["to"] = "notepad2"
    f = box["notepad2"]["file"]
    on_second = [f[0] + SECOND_X, f[1], f[2] + SECOND_X, f[3]]
    states["notepad2"] = {"image": "desktop.png", "second": "notepad2.png", "front": 1, "also": ["shell"],
                          "on": [{"do": "click", "box": [round(v, 1) for v in on_second], "to": "notepad2_menu"}]}
    states["notepad2_menu"] = {"image": "desktop.png", "second": "notepad2_menu.png", "front": 1, "also": ["shell"]}
    # Notepad is already open on the second display, but the window in front is on the first
    states["notepad2_behind"] = dict(states["notepad2"], front=0)
    sim.update(second_at=[SECOND_X, 0], second="second.png")
    (m.OUT / "dual.json").write_text(json.dumps(sim, ensure_ascii=False, indent=1), encoding="utf8")
    print("file menu on the second display:", on_second)


if __name__ == "__main__":
    main()
