"""Where is the quality/size knee for a gaussian encoding of this catalog?

Sweeps gaussian count and iteration budget on real catalog images and reports
PSNR against both the byte cost and the fit time. Fit time matters because the
encoding has to be precomputed offline for all 8644 images.
"""

import sys, math, time, glob, random
import numpy as np, torch, torch.nn.functional as F
from PIL import Image

sys.path.insert(0, str(__file__.rsplit("\\", 1)[0] if "\\" in __file__ else "."))
from fit_probe3 import load, render, BYTES_PER_GAUSSIAN, DEV


def fit(img, n, iters, lr=0.05):
    C, H, W = img.shape
    g = int(math.ceil(math.sqrt(n)))
    gy, gx = torch.meshgrid(
        torch.linspace(0, H - 1, g, device=DEV), torch.linspace(0, W - 1, g, device=DEV), indexing="ij"
    )
    mean = torch.stack([gx.reshape(-1), gy.reshape(-1)], -1)[:n].clone()
    small = F.interpolate(img[None], size=(g, g), mode="area")[0].permute(1, 2, 0).reshape(-1, 3)[:n].clone()
    spacing = max(H, W) / g
    logscale = torch.log(torch.full((n, 2), max(0.6, spacing * 0.6), device=DEV))
    rot = torch.zeros(n, 1, device=DEV)
    color = torch.logit(small.clamp(1e-4, 1 - 1e-4))
    opac = torch.full((n, 1), 2.0, device=DEV)
    for t in (mean, logscale, rot, color, opac):
        t.requires_grad_(True)
    R = max(2, min(10, int(math.ceil(spacing * 1.5))))
    opt = torch.optim.Adam(
        [
            {"params": [mean], "lr": lr * 6},
            {"params": [logscale], "lr": lr},
            {"params": [rot], "lr": lr},
            {"params": [color], "lr": lr * 2},
            {"params": [opac], "lr": lr},
        ]
    )
    tgt = img.permute(1, 2, 0)
    for it in range(iters):
        opt.zero_grad(set_to_none=True)
        F.mse_loss(render(mean, logscale, rot, color, opac, H, W, R), tgt).backward()
        opt.step()
    with torch.no_grad():
        mse = F.mse_loss(render(mean, logscale, rot, color, opac, H, W, R), tgt).item()
    return 10 * math.log10(1.0 / max(mse, 1e-12))


if __name__ == "__main__":
    if len(sys.argv) < 2:
        raise SystemExit(f"usage: {sys.argv[0]} <catalog_dir>")
    root = sys.argv[1]
    random.seed(0)
    files = glob.glob(f"{root}/**/*.jpg", recursive=True)[:600] + glob.glob(f"{root}/**/*.png", recursive=True)[:200]
    picks = random.sample(files, 4)
    for side in (768, 1024):
        for frac in (0.05, 0.10, 0.20):
            for iters in (400, 1500):
                ps, ts, ratios = [], [], []
                for f in picks:
                    img = load(f, max_side=side)
                    C, H, W = img.shape
                    tex = H * W
                    n = min(60000, max(64, int(tex * frac)))
                    t0 = time.time()
                    p = fit(img, n, iters)
                    dt = time.time() - t0
                    ps.append(p)
                    ts.append(dt)
                    ratios.append(n * BYTES_PER_GAUSSIAN / tex)
                print(
                    f"side={side} frac={frac:<5} iters={iters:<5} PSNR={np.mean(ps):5.2f} dB "
                    f"bytes/texel={np.mean(ratios):.2f} (BC7=1.00) fit={np.mean(ts):5.1f}s/img "
                    f"-> {np.mean(ts) * 8644 / 3600:.1f} h for catalog",
                    flush=True,
                )
