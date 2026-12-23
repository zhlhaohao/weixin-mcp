"""从 weixin.svg 生成程序图标资源（build 前手动跑一次，产物提交进仓库）。

产物（assets/）：
  icon.ico           多尺寸 ICO（16–256），窗口图标 + exe 资源图标（build.rs 嵌入）
  icon_online.ico    32x32 单层 ICO，托盘在线态——原色 #41B035
  icon_warn.ico      同形状，琥珀色——连接中 / 未登录
  icon_err.ico       同形状，红色——token 失效

用法：python assets/gen_icons.py
依赖：resvg-py（pip install resvg-py）、Pillow
"""
from __future__ import annotations

import io
from pathlib import Path

import resvg_py
from PIL import Image

HERE = Path(__file__).resolve().parent
SVG = HERE.parent / "weixin.svg"

# 托盘状态色（和 gui.rs 原三色圆点一致）
STATE_COLORS = {
    "online": "#41B035",
    "warn": "#DCA800",
    "err": "#DC3232",
}
ICO_SIZES = [16, 24, 32, 48, 64, 128, 256]


def render(color: str | None, size: int) -> Image.Image:
    svg = SVG.read_text(encoding="utf-8")
    if color is not None:
        svg = svg.replace('fill="#41B035"', f'fill="{color}"')
    png = bytes(resvg_py.svg_to_bytes(svg_string=svg, width=size, height=size))
    return Image.open(io.BytesIO(png)).convert("RGBA")


def main() -> None:
    HERE.mkdir(exist_ok=True)
    # ICO：Pillow 的 sizes 参数从基础图自动缩放生成各尺寸，基础图必须是最大的那张
    base = render(None, 256)
    base.save(HERE / "icon.ico", format="ICO", sizes=[(s, s) for s in ICO_SIZES])
    print("icon.ico", (HERE / "icon.ico").stat().st_size, "bytes", Image.open(HERE / "icon.ico").info.get("sizes"))

    # 托盘三态 32x32 单层 ICO（nwg Icon::builder 只吃 ICO/PNG 字节，不吃裸 RGBA）
    for name, color in STATE_COLORS.items():
        img = render(color, 256).resize((32, 32), Image.LANCZOS)
        img.save(HERE / f"icon_{name}.ico", format="ICO", sizes=[(32, 32)])
        print(f"icon_{name}.ico", (HERE / f"icon_{name}.ico").stat().st_size, "bytes")


if __name__ == "__main__":
    main()
