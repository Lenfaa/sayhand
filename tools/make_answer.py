"""Pretend desktop for answering questions and for an administrator window: writes answer.json and its pictures next to sim.json.

- prices: a page whose cheapest model is only visible after scrolling down.
- taskmgr: Task Manager, which runs as administrator, in front of the browser. Clicking the browser beside it works;
  keys would go to Task Manager, so the program has to bring the browser back first.

Run make_sim.py first. Needs the same Python as make_sim.py. Usage: python make_answer.py
"""
import json

from playwright.sync_api import sync_playwright

import make_sim as m

# made-up names, so the answer can only come from the page
MODELS = [("青鸟 2", "极好", "¥0.30"), ("墨云 XL", "很好", "¥0.22"), ("流光 3", "很好", "¥0.18"), ("白泽 Pro", "好", "¥0.12"),
          ("山海 1.5", "好", "¥0.09"), ("星砂", "一般", "¥0.06"), ("飞白 Lite", "一般", "¥0.004")]
INTRO = "".join(f"<p style='margin:0 0 18px'>{t}</p>" for t in [
    "文生图模型越来越多，价格差别也很大。下面的表格按画质从高到低列出了常见的几个模型，价格是生成一张 1024×1024 图片的费用。",
    "画质评价来自我们的盲测：每个模型生成同样的 50 个提示词，由 20 位测试者打分。速度按生成一张图的平均时间计算。",
    "需要注意的是，有些模型按次计费，有些按秒计费；表格里统一换算成了每张图的价格，方便比较。"])


def table(rows):
    cells = "".join(f"<tr><td>{n}</td><td>{q}</td><td>{p}</td></tr>" for n, q, p in rows)
    return f"<table style='border-collapse:collapse;font-size:20px;width:900px' cellpadding=14 border=1><tr style='background:#f1f3f4'><th>模型</th><th>画质</th><th>每张图价格</th></tr>{cells}</table>"


def article(down):
    head = "" if down else f"<h1 style='font-size:34px;margin:0 0 24px'>文生图模型价格一览</h1>{INTRO}"
    rows = MODELS[2:] if down else MODELS[:3]
    more = "" if down else "<p style='color:#777;margin-top:16px'>↓ 往下还有更多模型</p>"
    page = f"<div data-t=page style='padding:40px 120px;height:948px;overflow:hidden;font-size:18px;line-height:1.7'>{head}{table(rows)}{more}</div>"
    return m.with_taskbar(m.browser("文生图模型价格一览", "example.com/text-to-image-prices", page))


TASKMGR = """<div class=win data-t=tm style='left:520px;top:120px;width:880px;height:680px'><div class=bar><span>任务管理器</span><span><span>—</span><span>▢</span><span>✕</span></span></div>
<div style='padding:10px 16px;font-size:15px;border-bottom:1px solid #ddd'>进程 &nbsp;&nbsp; 性能 &nbsp;&nbsp; 应用历史记录 &nbsp;&nbsp; 启动应用 &nbsp;&nbsp; 用户 &nbsp;&nbsp; 详细信息 &nbsp;&nbsp; 服务</div>
<table style='width:100%;font-size:14px' cellpadding=7><tr style='color:#666'><td>名称</td><td>CPU</td><td>内存</td></tr>""" + "".join(
    f"<tr><td>{n}</td><td>{c}</td><td>{r}</td></tr>" for n, c, r in [("Google Chrome (12)", "2.1%", "1,204 MB"), ("Windows 资源管理器", "0.4%", "96 MB"), ("任务管理器", "0.8%", "41 MB"), ("系统", "0.2%", "0.1 MB")]) + "</table></div>"


def bing(url_only):
    page = "" if url_only else "<div style='text-align:center;padding-top:220px'><h1 style='font-size:64px;font-weight:500'>Microsoft Bing</h1><div style='margin:30px auto;width:620px;height:46px;border:1px solid #ccc;border-radius:23px'></div></div>"
    return m.with_taskbar(m.browser("必应" if not url_only else "新标签页", "bing.com" if not url_only else "bing.com|", page))


PAGES = dict(prices=article(False), prices_down=article(True), taskmgr=m.desktop(m.browser("新标签页", "<span style='color:#777'>在 Google 中搜索，或输入网址</span>", "") + TASKMGR),
             browser_bing_url=bing(True), bing=bing(False))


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
    page = [round(v, 1) for v in box["prices"]["page"]]
    states = {
        "prices": {"image": "prices.png", "on": [{"do": "scroll", "box": page, "to": "prices_down", "delay_ms": 60}]},
        "prices_down": {"image": "prices_down.png", "on": [{"do": "scroll", "box": page, "to": "prices", "delay_ms": 60}]},
        # Task Manager runs as administrator; once it is out of the way the browser is in front
        "taskmgr": {"image": "taskmgr.png", "admin": True, "admin_box": [round(v, 1) for v in box["taskmgr"]["tm"]], "back": "browser",
                    "on": [{"do": "click", "box": [round(v, 1) for v in box["taskmgr"]["addr"]], "to": "browser"}]},
        "browser": {"image": "browser.png", "on": [{"do": "type_text", "text": "bing", "to": "browser_bing_url", "delay_ms": 40}]},
        "browser_bing_url": {"image": "browser_bing_url.png", "on": [{"do": "hotkey", "text": "^enter$", "to": "bing", "delay_ms": 500}]},
        "bing": {"image": "bing.png"},
    }
    (m.OUT / "answer.json").write_text(json.dumps({"start": "prices", "states": states}, ensure_ascii=False, indent=1), encoding="utf8")
    print("page box:", page)


if __name__ == "__main__":
    main()
