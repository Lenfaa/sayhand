"""Draw the pretend desktop used by the record-only tests: pictures plus sim.json with the rules between them.

Needs Python with playwright and the installed Edge browser. Usage: python make_sim.py
"""
import html
import json
from pathlib import Path

from playwright.sync_api import sync_playwright

OUT = Path(__file__).resolve().parent.parent / "testdata" / "sim"
LINE = "今天天气不错"

CSS = """*{box-sizing:border-box;margin:0;font-family:'Segoe UI','Microsoft YaHei',sans-serif}
body{width:1920px;height:1080px;overflow:hidden;font-size:13px;color:#222;background:linear-gradient(135deg,#1f4e8c,#4b8fc9 60%,#9cc7e6);position:relative}
.task{position:absolute;left:0;bottom:0;width:1920px;height:48px;background:#eef2f7;display:flex;justify-content:center;align-items:center;gap:8px}
.task .i{width:40px;height:40px;display:flex;align-items:center;justify-content:center;font-size:22px;border-radius:4px}
.clock{position:absolute;right:16px;top:6px;text-align:right;font-size:12px;line-height:18px}
.desk{position:absolute;width:88px;text-align:center;color:#fff;text-shadow:0 1px 2px #000;font-size:12px}
.desk b{display:block;font-size:38px;height:52px;line-height:52px;font-weight:400}
.win{position:absolute;background:#fff;border:1px solid #888;box-shadow:0 8px 30px #0006;border-radius:8px;overflow:hidden}
.bar{height:32px;display:flex;justify-content:space-between;align-items:center;padding-left:12px;background:#f3f3f3}
.bar span span{display:inline-block;width:46px;text-align:center;line-height:32px}
.start{position:absolute;left:640px;top:300px;width:640px;height:720px;background:#f5f7fa;border-radius:8px;box-shadow:0 8px 30px #0006;padding:24px 32px}
.search{width:100%;height:36px;border:1px solid #aaa;border-bottom:2px solid #0067c0;border-radius:18px;background:#fff;padding:8px 16px;font-size:14px}
.pin{display:inline-block;width:92px;height:84px;text-align:center;font-size:12px;padding-top:8px}.pin b{display:block;font-size:28px;font-weight:400;height:40px}"""

START_ICON = "<svg width=20 height=20><rect width=9 height=9 fill=#0078d4 /><rect x=11 width=9 height=9 fill=#0078d4 /><rect y=11 width=9 height=9 fill=#0078d4 /><rect x=11 y=11 width=9 height=9 fill=#0078d4 /></svg>"
CHROME = "<svg width=24 height=24><circle cx=12 cy=12 r=11 fill=#db4437 /><path d='M12 12 L2.5 6.5 A11 11 0 0 0 12 23z' fill=#0f9d58 /><path d='M12 12 L12 23 A11 11 0 0 0 21.5 6.5z' fill=#ffcd40 /><circle cx=12 cy=12 r=5 fill=#4285f4 stroke=#fff stroke-width=1.5 /></svg>"


def desktop(body=""):
    desk = "".join(f"<div class=desk style='left:12px;top:{16 + 100 * i}px' {f'data-t={k}' if k else ''}><b>{g}</b>{n}</div>"
                   for i, (g, n, k) in enumerate([("🖥", "此电脑", ""), ("🗑", "回收站", ""), (CHROME, "Google Chrome", "desk_chrome")]))
    return desk + body + f"""<div class=task><span class=i data-t=start>{START_ICON}</span><span class=i>🔍</span><span class=i>📁</span>
<span class=i data-t=task_chrome>{CHROME}</span><span class=i>✉</span><div class=clock>15:20<br>2026/12/21 星期一</div></div>"""


def start_menu():
    pins = [("🌐", "Edge", ""), (CHROME, "Google Chrome", "pin_chrome"), ("📝", "记事本", "pin_notepad"), ("🧮", "计算器", "pin_calc"), ("🎨", "画图", ""), ("⚙", "设置", ""),
            ("📷", "照片", ""), ("🎵", "媒体播放器", ""), ("🕑", "时钟", ""), ("🛍", "应用商店", ""), ("📅", "日历", ""), ("💬", "微信", "")]
    p = "".join(f"<span class=pin {f'data-t={k}' if k else ''}><b>{g}</b>{n}</span>" for g, n, k in pins)
    return desktop(f"<div class=start><div class=search style='color:#777'>搜索应用、设置和文档</div><p style='margin:24px 0 10px;font-weight:600'>已固定</p>{p}</div>")


def results(query, icon, name):
    body = (f"<p style='margin:18px 0 8px;font-weight:600'>最佳匹配</p><div data-t=best style='background:#dbe9f8;border-radius:6px;padding:14px;display:flex;gap:14px;align-items:center'>"
            f"<span style='font-size:30px'>{icon}</span><span><b style='font-size:15px'>{name}</b><br>应用</span></div>") if name else "<p style='margin:40px 0;text-align:center'>没有找到结果</p>"
    return desktop(f"<div class=start><div class=search>{html.escape(query)}|</div>{body}</div>")


def window(title, x, y, w, h, body):
    return desktop(f"<div class=win style='left:{x}px;top:{y}px;width:{w}px;height:{h}px'><div class=bar><span>{title}</span><span><span>—</span><span>▢</span><span>✕</span></span></div>{body}</div>")


def notepad(text):
    return window(("*" if text else "") + "无标题 - 记事本", 420, 160, 1080, 720, f"""<div style='padding:6px 12px;border-bottom:1px solid #ddd'>文件 &nbsp; 编辑 &nbsp; 查看</div>
<div data-t=paper style='height:620px;padding:12px;font-size:16px'>{text}<span style='border-left:1px solid #000'>&nbsp;</span></div>
<div style='padding:4px 12px;border-top:1px solid #ddd;font-size:12px'>行 1，列 {len(text) + 1} &nbsp;&nbsp; UTF-8</div>""")


def calculator():
    keys = "".join(f"<span style='display:inline-block;width:86px;height:62px;line-height:62px;text-align:center;font-size:18px;background:#fafafa;margin:2px;border-radius:4px'>{k}</span>"
                   for k in ["%", "CE", "C", "⌫", "7", "8", "9", "×", "4", "5", "6", "−", "1", "2", "3", "+", "±", "0", ".", "="])
    return window("计算器", 760, 220, 380, 520, f"<div style='padding:10px 14px'>☰ 标准</div><div style='text-align:right;font-size:44px;padding:20px 16px'>0</div><div style='padding:0 8px'>{keys}</div>")


def browser(tab, url, page, focus=False):
    ring = "outline:2px solid #1a73e8;background:#fff" if focus else "background:#eee"
    return f"""<div style='position:absolute;inset:0 0 48px 0;background:#fff'><div style='height:40px;background:#dee1e6;padding:6px 8px'><span style='display:inline-block;width:240px;height:34px;background:#fff;border-radius:8px 8px 0 0;padding:8px 14px'>{tab}<span style='float:right'>×</span></span> &nbsp;＋</div>
<div style='height:44px;display:flex;align-items:center;gap:14px;padding:0 14px;border-bottom:1px solid #ddd'>←　→　⟳<div data-t=addr style='width:1500px;height:30px;border-radius:15px;padding:7px 16px;{ring}'>{url}</div></div>{page}</div>"""


def with_taskbar(b):
    return desktop(b)


def newtab(url="", focus=True):
    links = "".join(f"<span style='display:inline-block;width:110px;font-size:12px'><b style='display:block;font-size:26px;height:44px;font-weight:400'>{g}</b>{n}</span>" for g, n in [("▶", "YouTube"), ("📰", "新闻"), ("🛒", "购物")])
    return with_taskbar(browser("新标签页", url or "<span style='color:#777'>在 Google 中搜索，或输入网址</span>", f"<div style='text-align:center;padding-top:200px'><h1 style='font-size:72px;font-weight:500'>Google</h1><div style='margin:30px auto;width:580px;height:46px;border:1px solid #ccc;border-radius:23px;text-align:left;padding:13px 20px;color:#777'>在 Google 中搜索，或输入网址</div>{links}</div>", focus))


EVENTS = [("周例会", 0, 10, "#4285f4", ""), ("产品评审", 1, 15, "#0b8043", "event"), ("面试", 2, 10, "#f4511e", ""), ("牙医预约", 3, 11, "#d50000", ""), ("一对一沟通", 4, 14, "#8e24aa", "")]


def calendar(popup=False, moved=False):
    days = "".join(f"<div style='position:absolute;left:{260 + 230 * i}px;top:60px;width:230px;height:52px;text-align:center;border-left:1px solid #ddd;{'color:#1a73e8;font-weight:700' if i == 0 else ''}'>周{'一二三四五六日'[i]}<br><span style='font-size:20px'>{21 + i}</span></div>" for i in range(7))
    rows = "".join(f"<div style='position:absolute;left:200px;top:{112 + 74 * i}px;width:1700px;height:74px;border-top:1px solid #ddd;padding:2px 8px'>{8 + i}:00</div>" for i in range(11))
    ev = "".join(f"<div {f'data-t={k}' if k else ''} style='position:absolute;left:{262 + 230 * d}px;top:{113 + 74 * (h - 8)}px;width:222px;height:71px;background:{c};color:#fff;border-radius:4px;padding:6px 8px'>{n}<br>{h}:00 – {h + 1}:00</div>" for n, d, h, c, k in ((n, 4 if moved and k else d, h, c, k) for n, d, h, c, k in EVENTS))
    pop = """<div style='position:absolute;left:730px;top:560px;width:440px;height:210px;background:#fff;border-radius:8px;box-shadow:0 8px 30px #0007;padding:16px 20px'>
<div style='text-align:right;font-size:18px'><span data-t=edit title=编辑>✎</span> &nbsp;&nbsp; 🗑 &nbsp;&nbsp; ✉ &nbsp;&nbsp; ⋮ &nbsp;&nbsp; ✕</div><p style='font-size:22px;margin:10px 0'>产品评审</p><p>12月22日 星期二 · 15:00 – 16:00</p><p style='margin-top:12px'>🔔 提前 30 分钟</p></div>""" if popup else ""
    return with_taskbar(browser("Google 日历 - 2026年12月", "calendar.google.com/calendar/u/0/r/week", f"<div style='position:relative;height:940px'><div style='padding:14px 20px;font-size:20px'>☰ 📅 日历 &nbsp;&nbsp; <button style='padding:6px 14px'>今天</button> &nbsp; ‹ &nbsp; › &nbsp; 2026年12月</div>{days}{rows}{ev}{pop}</div>"))


def editor(day):
    return with_taskbar(browser("Google 日历 - 活动详情", "calendar.google.com/calendar/u/0/r/eventedit/x1", f"""<div style='padding:24px 60px;font-size:15px'><span style='font-size:22px'>✕</span> &nbsp;&nbsp; <span style='font-size:24px;border-bottom:1px solid #888;padding-right:300px'>产品评审</span>
<button data-t=save style='margin-left:60px;padding:10px 28px;background:#1a73e8;color:#fff;border:0;border-radius:20px;font-size:15px'>保存</button>
<p style='margin-top:30px'><span data-t=date style='background:#f1f3f4;padding:10px 14px'>2026年12月{day}日</span> &nbsp; <span style='background:#f1f3f4;padding:10px 14px'>15:00</span> &nbsp; 至 &nbsp; <span style='background:#f1f3f4;padding:10px 14px'>16:00</span> &nbsp; <span style='background:#f1f3f4;padding:10px 14px'>2026年12月{day}日</span></p><p style='margin-top:30px'>📍 添加地点</p><p style='margin-top:20px'>🔔 通知 30 分钟</p></div>"""))


def picker():
    cells = "".join(f"<span {'data-t=d25' if d == 25 else ''} style='position:absolute;left:{10 + 40 * ((d) % 7)}px;top:{70 + 34 * ((d) // 7)}px;width:40px;height:34px;line-height:34px;text-align:center;{'background:#1a73e8;color:#fff;border-radius:17px' if d == 22 else ''}'>{d}</span>" for d in range(1, 32))
    head = "".join(f"<span style='position:absolute;left:{10 + 40 * i}px;top:40px;width:40px;text-align:center;color:#777'>{c}</span>" for i, c in enumerate("一二三四五六日"))
    return editor(22) + f"<div style='position:absolute;left:62px;top:214px;width:300px;height:250px;background:#fff;box-shadow:0 6px 24px #0006;border-radius:6px'><b style='position:absolute;left:16px;top:12px'>2026年12月</b>{head}{cells}</div>"


def chat(sent):
    msg = "明天下午三点开会，别忘了带电脑。"
    b = lambda t, me: f"<div style='text-align:{'right' if me else 'left'};margin:14px 20px'><span style='display:inline-block;background:{'#95ec69' if me else '#fff'};padding:10px 14px;border-radius:6px;font-size:15px'>{t}</span></div>"
    return window("微信 - 小李", 460, 140, 1000, 780, f"""<div style='background:#ededed;height:560px;padding-top:10px'>{b('在吗？明天几点来着', False)}{b(msg, True) if sent else ''}</div>
<div style='height:188px;padding:14px 18px;font-size:15px;position:relative'>{'' if sent else msg}<button data-t=send style='position:absolute;right:20px;bottom:16px;width:92px;height:34px;background:#07c160;color:#fff;border:0;border-radius:4px'>发送(S)</button></div>""")


PAGES = dict(
    desktop=desktop(), start=start_menu(), s_notepad=results("记事本", "📝", "记事本"), s_calc=results("计算器", "🧮", "计算器"), s_chrome=results("chrome", CHROME, "Google Chrome"),
    s_none=results("？", "", ""), notepad=notepad(""), notepad_text=notepad(LINE), calc=calculator(), browser=newtab(), browser_url=newtab("calendar.google.com|"),
    calendar=calendar(), event=calendar(True), calendar25=calendar(moved=True), editor=editor(22), picker=picker(), editor25=editor(25), chat=chat(False), chat_sent=chat(True))


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    box = {}
    with sync_playwright() as p:
        b = p.chromium.launch(channel="msedge", headless=True)
        pg = b.new_page(viewport=dict(width=1920, height=1080), device_scale_factor=1)
        for name, body in PAGES.items():
            pg.set_content(f"<!doctype html><meta charset=utf-8><style>{CSS}</style><body>{body}</body>")
            pg.screenshot(path=str(OUT / f"{name}.png"))
            box[name] = {k: v for k, v in pg.evaluate("()=>[...document.querySelectorAll('[data-t]')].map(e=>{const r=e.getBoundingClientRect();return [e.dataset.t,[r.x,r.y,r.right,r.bottom]]})")}
        b.close()

    def click(page, target, to, do="click|double_click", **k):
        return {"do": do, "box": [round(v, 1) for v in box[page][target]], "to": to, **k}

    shell = [{"do": "hotkey", "text": "^(win|win\\+s)$", "to": "start"}, click("desktop", "start", "start"), click("desktop", "task_chrome", "browser", delay_ms=350)]
    typed = [{"do": "type_text", "text": "记事|notepad", "to": "s_notepad", "delay_ms": 150}, {"do": "type_text", "text": "计算|calc", "to": "s_calc", "delay_ms": 150},
             {"do": "type_text", "text": "chrome|浏览器|谷歌", "to": "s_chrome", "delay_ms": 150}, {"do": "type_text", "to": "s_none", "delay_ms": 150}]

    def found(page, to):
        return [{"do": "hotkey", "text": "^enter$", "to": to, "delay_ms": 350}, click(page, "best", to, delay_ms=350), {"do": "hotkey", "text": "^esc", "to": "desktop"}, *typed]

    url = {"do": "type_text", "text": "calendar\\.google|google\\.com/calendar", "to": "browser_url", "delay_ms": 40}
    go = {"do": "hotkey", "text": "^enter$", "to": "calendar", "delay_ms": 600}
    states = {
        "desktop": {"also": ["shell"], "on": [click("desktop", "desk_chrome", "browser", "double_click", delay_ms=350)]},
        "start": {"on": [*typed, click("start", "pin_notepad", "notepad", delay_ms=350), click("start", "pin_calc", "calc", delay_ms=350), click("start", "pin_chrome", "browser", delay_ms=350),
                         {"do": "hotkey", "text": "^(win|esc|escape)$", "to": "desktop"}]},
        "s_notepad": {"on": found("s_notepad", "notepad")}, "s_calc": {"on": found("s_calc", "calc")}, "s_chrome": {"on": found("s_chrome", "browser")}, "s_none": {"on": typed},
        "notepad": {"also": ["shell"], "on": [{"do": "type_text", "text": LINE, "to": "notepad_text", "delay_ms": 30}]},
        "notepad_text": {"also": ["shell"]}, "calc": {"also": ["shell"]},
        "browser": {"also": ["shell"], "on": [url]}, "browser_url": {"also": ["shell"], "on": [go]},
        "calendar": {"also": ["shell"], "on": [click("calendar", "event", "event", "click"), click("calendar", "event", "editor", "double_click", delay_ms=300)]},
        "event": {"also": ["shell"], "on": [click("event", "edit", "editor", delay_ms=300)]},
        "editor": {"also": ["shell"], "on": [click("editor", "date", "picker")]},
        "picker": {"also": ["shell"], "on": [click("picker", "d25", "editor25")]},
        "editor25": {"also": ["shell"], "on": [click("editor25", "save", "calendar25", delay_ms=300)]},
        "calendar25": {"also": ["shell"]},
        "chat": {"also": ["shell"], "on": [click("chat", "send", "chat_sent"), {"do": "hotkey", "text": "^(ctrl\\+)?enter$", "to": "chat_sent"}, {"do": "hotkey", "text": "^alt\\+s$", "to": "chat_sent"}]},
        "chat_sent": {"also": ["shell"]},
    }
    for k, s in states.items():
        s["image"] = f"{k}.png"
    (OUT / "sim.json").write_text(json.dumps({"start": "desktop", "shared": {"shell": shell}, "states": states}, ensure_ascii=False, indent=1), encoding="utf8")
    print(len(PAGES), "pictures,", sum(len(s.get("on", [])) for s in states.values()), "rules")


if __name__ == "__main__":
    main()
