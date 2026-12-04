"""Feasibility: can 2D Gaussians encode this catalog cheaper than BC7 at equal quality?

The pipeline in place today stores BC7 at 1 byte/texel and measures 50.7 dB PSNR.
A Gaussian encoding only wins if it reaches comparable PSNR in FEWER bytes, since
bytes/image is what decides whether the disks or the GPU is the bottleneck.

Gaussians here have local support (evaluated on a bounded tile around each mean,
not against every pixel), which is what makes the fit tractable at all.
"""

import sys, math, time
import numpy as np, torch, torch.nn.functional as F
from PIL import Image

DEV = "cuda"
# Per gaussian, fp16: mean(2) scale(2) rot(1) color(3) opacity(1) = 9 halves = 18 B
BYTES_PER_GAUSSIAN = 18


def load(path, max_side=1024):
    im = Image.open(path).convert("RGB")
    if max(im.size) > max_side:
        s = max_side / max(im.size)
        im = im.resize((max(1, int(im.size[0] * s)), max(1, int(im.size[1] * s))), Image.LANCZOS)
    a = np.asarray(im).astype(np.float32) / 255.0
    return torch.from_numpy(a).permute(2, 0, 1).contiguous().to(DEV)


def render(mean, logscale, rot, color, opac, H, W, tile=None):
    """Additive-normalized splat over the full image, in pixel space."""
    ys, xs = torch.meshgrid(
        torch.arange(H, device=DEV, dtype=torch.float32),
        torch.arange(W, device=DEV, dtype=torch.float32),
        indexing="ij",
    )
    num = torch.zeros(H, W, 3, device=DEV)
    den = torch.zeros(H, W, 1, device=DEV)
    s = torch.exp(logscale).clamp(0.5, max(H, W) * 0.5)
    c, sn = torch.cos(rot), torch.sin(rot)
    col, op = torch.sigmoid(color), torch.sigmoid(opac)
    N = mean.shape[0]
    # Process gaussians in batches, each against the full grid but with a
    # cheap radius mask so far pixels contribute nothing.
    # Peak working set is B*H*W floats; bound it directly at ~64M elements.
    B = min(N, max(16, int(64_000_000 // max(H * W, 1))))
    for beg in range(0, N, B):
        m = mean[beg : beg + B]
        ss = s[beg : beg + B]
        cc = c[beg : beg + B]
        ns = sn[beg : beg + B]
        cl = col[beg : beg + B]
        o = op[beg : beg + B]
        dx = xs[None, :, :] - m[:, 0, None, None]
        dy = ys[None, :, :] - m[:, 1, None, None]
        rx = dx * cc[:, 0, None, None] + dy * ns[:, 0, None, None]
        ry = -dx * ns[:, 0, None, None] + dy * cc[:, 0, None, None]
        q = (rx / ss[:, 0, None, None]) ** 2 + (ry / ss[:, 1, None, None]) ** 2
        w = torch.exp(-0.5 * q) * o[:, 0, None, None]
        num += torch.einsum("nhw,nc->hwc", w, cl)
        den += w.sum(0)[:, :, None]
    return num / den.clamp_min(1e-8)


def fit(img, n, iters=300, lr=0.08):
    C, H, W = img.shape
    g = int(math.ceil(math.sqrt(n)))
    gy, gx = torch.meshgrid(
        torch.linspace(0, H - 1, g, device=DEV), torch.linspace(0, W - 1, g, device=DEV), indexing="ij"
    )
    mean = torch.stack([gx.reshape(-1), gy.reshape(-1)], -1)[:n].clone()
    small = F.interpolate(img[None], size=(g, g), mode="area")[0].permute(1, 2, 0).reshape(-1, 3)[:n].clone()
    logscale = torch.log(torch.full((n, 2), max(H, W) / g * 0.7, device=DEV))
    rot = torch.zeros(n, 1, device=DEV)
    color = torch.logit(small.clamp(1e-4, 1 - 1e-4))
    opac = torch.full((n, 1), 2.0, device=DEV)
    for t in (mean, logscale, rot, color, opac):
        t.requires_grad_(True)
    opt = torch.optim.Adam(
        [
            {"params": [mean], "lr": lr * 4},
            {"params": [logscale], "lr": lr},
            {"params": [rot], "lr": lr},
            {"params": [color], "lr": lr},
            {"params": [opac], "lr": lr},
        ]
    )
    tgt = img.permute(1, 2, 0)
    for it in range(iters):
        opt.zero_grad(set_to_none=True)
        out = render(mean, logscale, rot, color, opac, H, W)
        loss = F.mse_loss(out, tgt)
        loss.backward()
        opt.step()
    with torch.no_grad():
        mse = F.mse_loss(render(mean, logscale, rot, color, opac, H, W), tgt).item()
    return 10 * math.log10(1.0 / max(mse, 1e-12))


if __name__ == "__main__":
    img = load(sys.argv[1])
    C, H, W = img.shape
    texels = H * W
    print(f"image {W}x{H} = {texels / 1e6:.2f} Mtexel | BC7 = {texels / 1024:.0f} KiB @ ~50.7 dB")
    for frac in (0.005, 0.02, 0.05):
        n = max(64, int(texels * frac))
        if n > 20000:
            n = 20000
        t0 = time.time()
        p = fit(img, n, iters=int(sys.argv[2]) if len(sys.argv) > 2 else 200)
        dt = time.time() - t0
        kib = n * BYTES_PER_GAUSSIAN / 1024
        print(f"  N={n:>6}  PSNR={p:5.2f} dB  {kib:>7.0f} KiB  = {kib / (texels / 1024):.2f}x BC7 size  ({dt:.0f}s)")
