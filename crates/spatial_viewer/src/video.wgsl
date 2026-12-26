// Packed rawvideo planes. Byte offsets need not be word-aligned, even for
// the start of U or V. The last word alone may have trailing zero bytes.
struct Params {
    src: vec2u,
    dst: vec2u,
    subsample: vec2u,
    bytes: u32,
    interleaved: u32,
    chroma_origin: vec2f,
    shift: u32,
    full: u32,
    kr: f32,
    kb: f32,
}
@group(0) @binding(0) var<uniform> p: Params;
@group(0) @binding(1) var<storage, read> words: array<u32>;
@group(0) @binding(2) var<storage, read_write> rows: array<vec4f>;
@group(0) @binding(3) var previous: texture_2d<f32>;
@group(0) @binding(4) var dst: texture_storage_2d<rgba8unorm, write>;

fn code(i: u32) -> f32 {
    let b = i * p.bytes;
    let bits = words[b >> 2u] >> ((b & 3u) * 8u + p.shift);
    return f32(bits & select(255u, 1023u, p.bytes == 2u));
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
    if p.bytes == 0u { return unpack4x8unorm(words[idx]); }
    let shape = (p.src + p.subsample - 1u) / p.subsample;
    let uv = (vec2f(q) - p.chroma_origin) / vec2f(p.subsample);
    let ij = vec2i(floor(uv));
    let t = fract(uv);
    let c = mix(mix(uv_at(ij, shape), uv_at(ij+vec2i(1,0), shape), t.x),
                mix(uv_at(ij+vec2i(0,1), shape), uv_at(ij+vec2i(1), shape), t.x), t.y);
    let scale = select(1.0,4.0,p.bytes == 2u);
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
        let d = (f32(i)-center)/scale;
        let x = d * 3.14159265359;
        var weight = 1.0;
        if abs(x) > 0.00001 { weight = 3.0*sin(x)*sin(x/3.0)/(x*x); }
        var color: vec4f;
        if axis == 1u {
            color = rows[i*p.dst.x+q.x];
        } else {
            if mip {
                color = textureLoad(previous, vec2u(i,q.y), 0);
            } else {
                color = unpack(vec2u(i,q.y));
                color = vec4f(linear(color.rgb),color.a);
            }
            color = vec4f(color.rgb*color.a,color.a);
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

@compute @workgroup_size(8,8)
fn horizontal(@builtin(global_invocation_id) id: vec3u) {
    let q = id.xy;
    if q.x>=p.dst.x || q.y>=p.src.y {return;}
    if all(p.src == p.dst) {
        textureStore(dst,q,unpack(q));
    } else {
        rows[q.y*p.dst.x+q.x] = filter_axis(q,0u,p.bytes==3u);
    }
}

@compute @workgroup_size(8,8)
fn vertical(@builtin(global_invocation_id) id: vec3u) {
    let q = id.xy;
    if any(q>=p.dst) {return;}
    let c = filter_axis(q,1u,false);
    textureStore(dst,q,vec4f(srgb(saturate(c.rgb/max(c.a,0.000001))),c.a));
}
