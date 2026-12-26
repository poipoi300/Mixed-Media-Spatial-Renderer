// Packed rawvideo planes. Byte offsets need not be word-aligned, even for
// the start of U or V. The last word alone may have trailing zero bytes.
struct Params {
    src: vec2u,
    dst: vec2u,
    subsample: vec2u,
    depth: u32, // 0 for RGBA, 1 for a mip, 8/10/12 for YUV
    interleaved: u32,
    chroma_origin: vec2f,
    shift: u32,
    full: u32,
    kr: f32,
    kb: f32,
    stride_words: u32,
    _pad: u32,
}
@group(0) @binding(0) var<uniform> p: Params;
@group(0) @binding(1) var<storage, read> words: array<u32>;
@group(0) @binding(2) var<storage, read_write> rows: array<vec4f>;
@group(0) @binding(3) var previous: texture_2d_array<f32>;
@group(0) @binding(4) var dst: texture_storage_2d_array<rgba8unorm, write>;

// Each packed frame starts with its stable array layer. Skipping a
// paused stream must never shift the other streams into its texture.
var<private> layer: u32;
var<private> base: u32;
var<private> row_base: u32;
fn select_frame(z: u32) {
    layer = words[z*p.stride_words];
    base = z*p.stride_words + 1u;
    row_base = z*p.dst.x*p.src.y;
}

fn code(i: u32) -> f32 {
    let b = i * select(1u, 2u, p.depth > 8u);
    let bits = words[base + (b >> 2u)] >> ((b & 3u) * 8u + p.shift);
    return f32(bits & ((1u << p.depth) - 1u));
}

fn uv_at(ij: vec2i, shape: vec2u) -> vec2f {
    let q = vec2u(clamp(ij, vec2i(0), vec2i(shape)-1));
    let i = q.y * shape.x + q.x;
    let u = p.src.x * p.src.y + i * (1u + p.interleaved);
    let v = u + select(shape.x * shape.y, 1u, p.interleaved != 0u);
    return vec2f(code(u), code(v));
}

fn unpack(q: vec2u) -> vec4f {
    let idx = q.y * p.src.x + q.x;
    if p.depth == 0u { return unpack4x8unorm(words[base+idx]); }
    let shape = (p.src + p.subsample - 1u) / p.subsample;
    let uv = (vec2f(q) - p.chroma_origin) / vec2f(p.subsample);
    let ij = vec2i(floor(uv));
    let t = fract(uv);
    let c = mix(mix(uv_at(ij, shape), uv_at(ij+vec2i(1,0), shape), t.x),
                mix(uv_at(ij+vec2i(0,1), shape), uv_at(ij+vec2i(1), shape), t.x), t.y);
    let scale = f32(1u << (p.depth - 8u));
    let peak = scale * 256.0 - 1.0;
    let y = (code(idx) - select(16.0*scale,0.0,p.full != 0u)) /
             select(219.0*scale,peak,p.full != 0u);
    let cbcr = (c - 128.0*scale) / select(224.0*scale,peak,p.full != 0u);
    let rb = 2.0 * (1.0 - vec2f(p.kr,p.kb)) * cbcr.yx;
    let g = -dot(vec2f(p.kr,p.kb),rb) / (1.0-p.kr-p.kb);
    return vec4f(saturate(y + vec3f(rb.x,g,rb.y)),1.0);
}

fn linear(rgb: vec3f) -> vec3f {
    return select(pow((rgb + 0.055) / 1.055, vec3f(2.4)), rgb / 12.92, rgb <= vec3f(0.04045));
}

fn srgb(rgb: vec3f) -> vec3f {
    return select(1.055*pow(rgb,vec3f(1.0/2.4))-0.055, 12.92*rgb, rgb <= vec3f(0.0031308));
}

// An 8-row mip tile covers at most 8 * 3 source rows (3 -> 1 is
// the largest mip ratio), plus two Lanczos halos of 3 * 3 rows.
var<workgroup> tile: array<vec4f, 336>;
var<private> first_row: u32;

// Same separable linear-light premultiplied Lanczos3 as spatial_api::resample.
// Truncate and renormalize at the edge. Clamp each pass to its main lobe.
fn filter_axis(q: vec2u, axis: u32, mip: bool) -> vec4f {
    let scale = f32(p.src[axis]) / f32(p.dst[axis]);
    let center = (f32(q[axis])+0.5)*scale - 0.5;
    let first = u32(max(0.0,ceil(center-3.0*scale)));
    let last = min(p.src[axis]-1u,u32(center+3.0*scale));
    var sum = vec4f(0);
    var weights = 0.0;
    var low = vec4f(1);
    var high = vec4f(0);
    for (var i=first; i<=last; i++) {
        // At a sinc zero (e.g. row 45 while resizing 91 to 45) rounding a
        // center first can admit an unrelated color to the anti-ring clamp.
        // The difference is bounded by the filter radius even if the two
        // unsigned products wrap at large dimensions.
        let delta = i32((2u*i+1u)*p.dst[axis] - (2u*q[axis]+1u)*p.src[axis]);
        let d = f32(delta)/(2.0*f32(p.src[axis]));
        let x = d * 3.14159265359;
        var weight = 1.0;
        if abs(x) > 0.00001 { weight = 3.0*sin(x)*sin(x/3.0)/(x*x); }
        var color: vec4f;
        if axis == 1u {
            if mip {
                color = tile[(i-first_row)*8u+(q.x%8u)];
            } else {
                color = rows[row_base+i*p.dst.x+q.x];
            }
        } else {
            if mip {
                color = textureLoad(previous, vec2u(i,q.y), layer, 0);
            } else {
                color = unpack(vec2u(i,q.y));
            }
            // Avoid hardware sRGB approximation before negative Lanczos taps.
            color = vec4f(linear(color.rgb)*color.a,color.a);
        }
        sum += weight*color;
        weights += weight;
        if abs(d) < 1.0 {
            low = min(low,color);
            high = max(high,color);
        }
    }
    return clamp(sum/weights,low,high);
}

fn output_color(c: vec4f) -> vec4f {
    return vec4f(srgb(saturate(c.rgb/max(c.a,0.000001))),c.a);
}

// Generate one mip in one dispatch, retaining full f32 precision between
// axes. All lanes participate in the barrier, including partial edge tiles.
fn mip_tile(q: vec2u, local: vec2u) {
    let scale = f32(p.src.y)/f32(p.dst.y);
    let start = q.y-local.y;
    let end = min(start+8u,p.dst.y);
    first_row = u32(max(0.0,ceil((f32(start)+0.5)*scale-0.5-3.0*scale)));
    let last = min(p.src.y-1u,u32((f32(end)-0.5)*scale-0.5+3.0*scale));
    if q.x<p.dst.x {
        for (var y=first_row+local.y; y<=last; y+=8u) {
            tile[(y-first_row)*8u+local.x] = filter_axis(vec2u(q.x,y),0u,true);
        }
    }
    workgroupBarrier();
    if all(q<p.dst) {
        textureStore(dst,q,layer,output_color(filter_axis(q,1u,true)));
    }
}

@compute @workgroup_size(8,8)
fn horizontal(@builtin(global_invocation_id) id: vec3u, @builtin(local_invocation_id) local: vec3u) {
    select_frame(id.z);
    let q = id.xy;
    if p.depth == 1u {
        mip_tile(q,local.xy);
    } else if q.x<p.dst.x && q.y<p.src.y {
        if all(p.src == p.dst) {
            textureStore(dst,q,layer,unpack(q));
        } else {
            rows[row_base+q.y*p.dst.x+q.x] = filter_axis(q,0u,false);
        }
    }
}

@compute @workgroup_size(8,8)
fn vertical(@builtin(global_invocation_id) id: vec3u) {
    select_frame(id.z);
    let q = id.xy;
    if any(q>=p.dst) {return;}
    textureStore(dst,q,layer,output_color(filter_axis(q,1u,false)));
}
