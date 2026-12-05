#!/usr/bin/env python3
"""把启动画面 logo 拆成两张 alpha 遮罩：波浪（waves.png）和字标（word.png）。

启动画面要让波浪跟主题色走、字标保持黑白，所以不能再用一张烘焙好颜色的 PNG。
这里按「饱和度高的是波浪、其余是字标」把原图拆开，两个输出都是白色 + 原来的 alpha，
页面上用 CSS `-webkit-mask` + `background-color` 上色，形状完全保持原美术。

用法（仓库根目录）：python scripts/make-splash-masks.py
改动 logo 美术后重跑一次即可，不用手工抠图。

Split the splash logo into two alpha masks: the wave mark (waves.png) and the wordmark
(word.png). Both outputs are white with the original alpha, so the page can tint them with
`-webkit-mask` + `background-color`. Re-run this after replacing the logo artwork.
"""

from pathlib import Path

import numpy as np
from PIL import Image

SPLASH = Path(__file__).resolve().parents[1] / "apps" / "app" / "loading" / "splash"


def split(source: Path) -> tuple[Image.Image, Image.Image]:
    rgba = np.array(Image.open(source).convert("RGBA")).astype(np.int16)
    rgb, alpha = rgba[..., :3], rgba[..., 3]
    visible = alpha > 0

    mx, mn = rgb.max(axis=2), rgb.min(axis=2)
    saturation = np.where(mx > 0, (mx - mn) / np.maximum(mx, 1), 0.0)

    # 波浪是唯一有颜色的部分，字标是纯灰/黑白。
    # The wave mark is the only coloured part; the wordmark is neutral.
    waves = visible & (saturation > 0.2)

    # 抗锯齿边缘可能把颜色冲淡，把紧贴波浪的偏紫像素也算进来（只补一圈）。
    # Anti-aliased edges fade towards the background: pull in one ring of purplish pixels.
    purpleish = visible & (rgb[..., 2] > rgb[..., 0] + 4)
    grown = waves.copy()
    for dy, dx in ((1, 0), (-1, 0), (0, 1), (0, -1)):
        shifted = np.roll(np.roll(waves, dy, axis=0), dx, axis=1)
        grown |= shifted & purpleish
    waves = grown

    words = visible & ~waves

    def mask(keep: np.ndarray) -> Image.Image:
        out = np.zeros((*keep.shape, 4), dtype=np.uint8)
        out[..., :3] = 255
        out[..., 3] = np.where(keep, alpha, 0).astype(np.uint8)
        return Image.fromarray(out, "RGBA")

    return mask(waves), mask(words)


def main() -> None:
    # 深色主题那张当基准（两张的波浪形状一致，字标颜色不同但形状相同）。
    # Use the dark one as the reference: both share the same shapes.
    waves, words = split(SPLASH / "logo-dark.png")
    waves.save(SPLASH / "waves.png")
    words.save(SPLASH / "word.png")

    # 自检：两张遮罩的覆盖应该和原图的可见像素基本一致。
    # Sanity check: the two masks should cover what the original shows.
    for name in ("logo-dark", "logo-light"):
        source = np.array(Image.open(SPLASH / f"{name}.png").convert("RGBA"))[..., 3] > 0
        covered = (np.array(waves)[..., 3] > 0) | (np.array(words)[..., 3] > 0)
        missing = int((source & ~covered).sum())
        extra = int((covered & ~source).sum())
        print(f"{name}: visible={int(source.sum())} missing={missing} extra={extra}")

    print("wrote", SPLASH / "waves.png", "and", SPLASH / "word.png")


if __name__ == "__main__":
    main()
