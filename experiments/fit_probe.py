"""Can 2D Gaussians encode this catalog's images at a size/quality that beats BC7?

Fits N 2D gaussians to an image by gradient descent (the same representation the
GPS paper splats), and reports PSNR vs the bytes the fit costs. The comparison
point is the pipeline in place today: BC7 at 1 byte/texel, measured at 50.7 dB.
"""

import sys, time, math
import torch, torch.nn.functional as F
from PIL import Image
import numpy as np

DEV = "cuda"


def load(path, max_side=1024):
    im = Image.open(path).convert("RGB")
    if max(im.size) > max_side:
        s = max_side / max(im.size)
        im = im.resize((max(1, int(im.size[0] * s)), max(1, int(im.size[1] * s))), Image.LANCZOS)
    a = torch.from_numpy(np.asarray(im).astype(np.float32) / 255.0)
    return a.permute(2, 0, 1).to(DEV), im.size


def fit(img, n_gauss, iters=600, lr=0.05):
    C, H, W = img.shape
    ys, xs = torch.meshgrid(torch.linspace(-1, 1, H, device=DEV), torch.linspace(-1, 1, W, device=DEV), indexing="ij")
    grid = torch.stack([xs, ys], -1).reshape(-1, 2)  # [P,2]
    # init from a coarse grid of the image so colors start sane
    g = int(math.ceil(math.sqrt(n_gauss)))
    lin = torch.linspace(-1, 1, g, device=DEV)
    my, mx = torch.meshgrid(lin, lin, indexing="ij")
    mean = torch.stack([mx.reshape(-1), my.reshape(-1)], -1)[:n_gauss].clone()
    small = F.interpolate(img[None], size=(g, g), mode="area")[0].permute(1, 2, 0).reshape(-1, 3)[:n_gauss].clone()
    scale = torch.full((n_gauss, 2), math.log(2.0 / g), device=DEV)
    rot = torch.zeros(n_gauss, 1, device=DEV)
    color = torch.logit(small.clamp(1e-4, 1 - 1e-4))
    opac = torch.full((n_gauss, 1), 2.0, device=DEV)
    params = [
        mean.requires_grad_(),
        scale.requires_grad_(),
        rot.requires_grad_(),
        color.requires_grad_(),
        opac.requires_grad_(),
    ]
    opt = torch.optim.Adam(
        [
            {"params": [mean], "lr": lr * 0.4},
            {"params": [scale], "lr": lr},
            {"params": [rot], "lr": lr},
            {"params": [color], "lr": lr},
            {"params": [opac], "lr": lr},
        ]
    )
    target = img.permute(1, 2, 0).reshape(-1, 3)
    CHUNK = max(1, int(2_000_000 // max(n_gauss, 1)) * 256)
    for it in range(iters):
        opt.zero_grad(set_to_none=True)
        total = 0.0
        for beg in range(0, grid.shape[0], CHUNK):
            # Rebuilt per chunk: each chunk runs its own backward, which frees
            # the graph, so shared preamble tensors cannot be reused across them.
            s = torch.exp(scale).clamp(1e-4, 1.0)
            c, sn = torch.cos(rot), torch.sin(rot)
            col = torch.sigmoid(color)
            op = torch.sigmoid(opac)[:, 0]
            gsub = grid[beg : beg + CHUNK]
            tsub = target[beg : beg + CHUNK]
            d = gsub[:, None, :] - mean[None, :, :]
            dx = d[..., 0] * c[:, 0] + d[..., 1] * sn[:, 0]
            dy = -d[..., 0] * sn[:, 0] + d[..., 1] * c[:, 0]
            q = (dx / s[:, 0]) ** 2 + (dy / s[:, 1]) ** 2
            w = torch.exp(-0.5 * q) * op
            out = (w @ col) / w.sum(1, keepdim=True).clamp_min(1e-6)
            l = F.mse_loss(out, tsub, reduction="sum")
            l.backward()
            total += l.detach()
        opt.step()
    with torch.no_grad():
        s = torch.exp(scale).clamp(1e-4, 1.0)
        c, sn = torch.cos(rot), torch.sin(rot)
        col = torch.sigmoid(color)
        op = torch.sigmoid(opac)[:, 0]
        se = 0.0
        for beg in range(0, grid.shape[0], CHUNK):
            gsub = grid[beg : beg + CHUNK]
            tsub = target[beg : beg + CHUNK]
            d = gsub[:, None, :] - mean[None, :, :]
            dx = d[..., 0] * c[:, 0] + d[..., 1] * sn[:, 0]
            dy = -d[..., 0] * sn[:, 0] + d[..., 1] * c[:, 0]
            q = (dx / s[:, 0]) ** 2 + (dy / s[:, 1]) ** 2
            w = torch.exp(-0.5 * q) * op
            out = (w @ col) / w.sum(1, keepdim=True).clamp_min(1e-6)
            se += F.mse_loss(out, tsub, reduction="sum").item()
        mse = se / (grid.shape[0] * 3)
        psnr = 10 * math.log10(1.0 / max(mse, 1e-12))
    return psnr


if __name__ == "__main__":
    path = sys.argv[1]
    img, size = load(path)
    C, H, W = img.shape
    texels = H * W
    print(f"image {W}x{H} = {texels / 1e6:.2f} Mtexel   BC7 bytes = {texels / 1024:.0f} KiB")
    for frac in (0.02, 0.05, 0.10, 0.25):
        n = max(64, int(texels * frac))
        if n > 60000:
            continue
        t0 = time.time()
        psnr = fit(img, n, iters=400)
        dt = time.time() - t0
        # per-gaussian: mean(2)+scale(2)+rot(1)+color(3)+opacity(1) at fp16 = 18 B
        b = n * 18
        print(
            f"  N={n:>6} ({frac:>5.0%} of texels)  PSNR={psnr:5.2f} dB  bytes={b / 1024:>7.0f} KiB  ratio_vs_BC7={b / (texels / 1.0):.2f}x  fit={dt:.1f}s"
        )
