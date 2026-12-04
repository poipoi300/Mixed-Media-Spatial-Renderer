"""Feasibility: 2D Gaussians vs BC7 as the *storage* format for this catalog.

The question that decides the whole redesign: at the quality BC7 already gives
(50.7 dB), does a Gaussian encoding need MORE or FEWER bytes per image? Bytes per
image is what decides whether the disks or the GPU bound the viewer.

Gaussians are evaluated with true local support: each one only touches pixels in
a bounded box around its mean (3 sigma), scattered with index_add_. That is O(N *
footprint) instead of O(N * pixels), which is what makes a real fit tractable.
"""

import sys, math, time
import numpy as np, torch, torch.nn.functional as F
from PIL import Image

DEV = "cuda"
BYTES_PER_GAUSSIAN = 18  # fp16: mean2 scale2 rot1 rgb3 opacity1


def load(path, max_side=768):
    im = Image.open(path).convert("RGB")
    if max(im.size) > max_side:
        s = max_side / max(im.size)
        im = im.resize((max(1, int(im.size[0] * s)), max(1, int(im.size[1] * s))), Image.LANCZOS)
    return torch.from_numpy(np.asarray(im).astype(np.float32) / 255.0).permute(2, 0, 1).contiguous().to(DEV)


def render(mean, logscale, rot, color, opac, H, W, R):
    """Splat each gaussian into a (2R+1)^2 window around its mean."""
    N = mean.shape[0]
    off = torch.arange(-R, R + 1, device=DEV, dtype=torch.float32)
    oy, ox = torch.meshgrid(off, off, indexing="ij")  # [K,K]
    K = 2 * R + 1
    base = torch.floor(mean)  # [N,2]
    px = base[:, 0, None, None] + ox[None]  # [N,K,K]
    py = base[:, 1, None, None] + oy[None]
    dx = px - mean[:, 0, None, None]
    dy = py - mean[:, 1, None, None]
    s = torch.exp(logscale).clamp(0.5, 64.0)
    c, sn = torch.cos(rot), torch.sin(rot)
    rx = dx * c[:, 0, None, None] + dy * sn[:, 0, None, None]
    ry = -dx * sn[:, 0, None, None] + dy * c[:, 0, None, None]
    q = (rx / s[:, 0, None, None]) ** 2 + (ry / s[:, 1, None, None]) ** 2
    w = torch.exp(-0.5 * q) * torch.sigmoid(opac)[:, 0, None, None]  # [N,K,K]
    inside = (px >= 0) & (px < W) & (py >= 0) & (py < H)
    w = w * inside
    idx = (py.clamp(0, H - 1) * W + px.clamp(0, W - 1)).long().reshape(-1)  # [N*K*K]
    col = torch.sigmoid(color)  # [N,3]
    wc = (w[..., None] * col[:, None, None, :]).reshape(-1, 3)
    num = torch.zeros(H * W, 3, device=DEV).index_add_(0, idx, wc)
    den = torch.zeros(H * W, 1, device=DEV).index_add_(0, idx, w.reshape(-1, 1))
    return (num / den.clamp_min(1e-8)).reshape(H, W, 3)


def fit(img, n, iters=300, lr=0.05):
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
    R = max(2, min(12, int(math.ceil(spacing * 1.5))))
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
        loss = F.mse_loss(render(mean, logscale, rot, color, opac, H, W, R), tgt)
        loss.backward()
        opt.step()
    with torch.no_grad():
        mse = F.mse_loss(render(mean, logscale, rot, color, opac, H, W, R), tgt).item()
    return 10 * math.log10(1.0 / max(mse, 1e-12)), R


if __name__ == "__main__":
    path = sys.argv[1]
    iters = int(sys.argv[2]) if len(sys.argv) > 2 else 300
    img = load(path)
    C, H, W = img.shape
    texels = H * W
    print(f"{W}x{H} = {texels / 1e6:.2f} Mtexel | BC7 {texels / 1024:.0f} KiB @ ~50.7 dB", flush=True)
    for frac in (0.02, 0.05, 0.10, 0.20):
        n = min(30000, max(64, int(texels * frac)))
        t0 = time.time()
        p, R = fit(img, n, iters)
        dt = time.time() - t0
        kib = n * BYTES_PER_GAUSSIAN / 1024
        print(
            f"  N={n:>6} R={R:<2} PSNR={p:5.2f} dB  {kib:>6.0f} KiB = {kib / (texels / 1024):.2f}x BC7  ({dt:.0f}s)",
            flush=True,
        )
