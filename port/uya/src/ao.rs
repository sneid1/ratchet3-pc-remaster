//! Ambient occlusion, the `ambient_occlusion` option (`enhance::ao`): each pixel of the level's static world (sky, terrain, ties,
//! shrubs) and of its mobies is darkened by how much of the hemisphere above it the depth buffer shows closed in (corners, the
//! foot of walls, crevices, the ground under a crate or where Ratchet stands). The effects, the EE's own primitives drawn after
//! the effect pass and the 2D layer draw after it, untouched.
//!
//! The frame's steps (`Native::render_frame`), when the static world was drawn:
//! - the occluders (`replay::Cmd::Occluders`, into `mask`), after the static world's passes and before the mobies: the frame's
//!   opaque moby draws (`objects::Pipelines::draw_occluders`, at the places the moby runs draw them, between two frames too)
//!   into the depth buffer, each writing 0 into a mask cleared to 1, so the occlusion sees the mobies;
//! - `begin`: the occlusion (`fs_ao`) from that depth at half the picture's size (one value a 2 x 2 block, made at the block's
//!   first pixel, with that pixel's depth beside it in a second target, which the smoothing weighs the value by), smoothed over
//!   the 3 x 3 values around a pixel whose own pixels are of about its depth (`smoothed`), multiplies the picture (`fs_apply`):
//!   the static world takes the shade the mobies and itself cast;
//! - the mobies draw as they do without the option (at the depths their own occluder pass wrote: the same vertices through the
//!   same vertex shader, so their test passes);
//! - `mobies`, after the moby runs and before the effects: the same occlusion multiplies the pixels the mask marks (`fs_mobies`),
//!   the mobies' own shade. A glow, a fade or an added shine is no occluder and is not marked, so what is drawn over the world
//!   is not darkened (one over a moby's pixel is, with the moby).
//!
//! The occlusion: each pixel's view-space position (the depth buffer's projection, `native::NEAR` and `FAR`, and the camera's
//! tangents), its normal from the nearer neighbour on each axis, and 8 (low) or 16 (high) points of the hemisphere within
//! `RADIUS` world units, each turned per pixel, compared with the depth the buffer holds where each projects; it fades out with
//! the frame's fog (F / 255 at the pixel's depth: a fogged pixel is mostly fog colour, which nothing occludes). The multiply
//! leaves the picture's alpha (the frame's alpha, which the glow pass reads) as it was.

/// The hemisphere's radius in world units and how much of the occlusion darkens the picture.
const RADIUS: f32 = 1.0;
pub(crate) const STRENGTH: f32 = 0.7;

const SHADER: &str = r#"
struct U { tan: vec4<f32>, fog: vec4<f32>, size: vec4<f32>, opt: vec4<f32> };
@group(0) @binding(0) var<uniform> u: U;
@group(0) @binding(1) var depth: texture_depth_2d;
@group(0) @binding(2) var occl: texture_2d<f32>;
@group(0) @binding(3) var mask: texture_2d<f32>;
@group(0) @binding(4) var zs: texture_2d<f32>;

@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
}

// The depth buffer's projection (`native::Camera::matrix`): reversed depth NEAR / (FAR - NEAR) x (FAR / z - 1), z the view depth.
fn view_z(d: f32) -> f32 {
    return u.size.z * u.size.w / (u.size.z + d * (u.size.w - u.size.z));
}

fn load_d(p: vec2<i32>) -> f32 {
    return textureLoad(depth, clamp(p, vec2<i32>(0), vec2<i32>(u.size.xy) - vec2<i32>(1)), 0);
}

// View space: x right, y up, z the view depth.
fn view_pos(px: vec2<f32>, d: f32) -> vec3<f32> {
    let z = view_z(d);
    let ndc = vec2<f32>(px.x / u.size.x * 2.0 - 1.0, 1.0 - px.y / u.size.y * 2.0);
    return vec3<f32>(ndc.x * u.tan.x * z, ndc.y * u.tan.y * z, z);
}

fn pos_at(q: vec2<i32>) -> vec3<f32> {
    return view_pos(vec2<f32>(q) + vec2<f32>(0.5), load_d(q));
}

// The occlusion pass's two targets: the occlusion, and the depth buffer's value at the pixel it was made at (`smoothed` weighs each
// value by its view depth: a read of a half-size texture instead of the full-size depth at every other pixel, the same value).
struct AoOut {
    @location(0) ao: vec4<f32>,
    @location(1) z: vec4<f32>,
};

// Drawn at half the picture's size (HIGH: the texel at.xy stands for the 2 x 2 pixels from 2 at.xy, whose first pixel it is
// computed at) or a quarter (LOW: the 4 x 4 pixels from 4 at.xy, computed at the one diagonally in from their first, 4 at.xy + 1).
@fragment fn fs_ao(@builtin(position) at: vec4<f32>) -> AoOut {
    let b = i32(u.opt.y);
    let q = vec2<i32>(at.xy) * b + vec2<i32>((b - 2) / 2);
    let d = load_d(q);
    let z = vec4<f32>(d, 0.0, 0.0, 1.0);
    if (d <= 0.0) {
        return AoOut(vec4<f32>(1.0), z);
    }
    let p = view_pos(vec2<f32>(q) + vec2<f32>(0.5), d);
    let pl = pos_at(q - vec2<i32>(1, 0));
    let pr = pos_at(q + vec2<i32>(1, 0));
    let pu = pos_at(q - vec2<i32>(0, 1));
    let pd = pos_at(q + vec2<i32>(0, 1));
    let dx = select(pr - p, p - pl, abs(pl.z - p.z) < abs(pr.z - p.z));
    let dy = select(pd - p, p - pu, abs(pu.z - p.z) < abs(pd.z - p.z));
    var n = normalize(cross(dx, dy));
    if (dot(n, p) > 0.0) {
        n = -n;
    }
    let a = select(vec3<f32>(1.0, 0.0, 0.0), vec3<f32>(0.0, 1.0, 0.0), abs(n.x) > 0.9);
    let t0 = normalize(a - n * dot(a, n));
    let t1 = cross(n, t0);
    // Interleaved gradient noise turns each pixel's samples.
    let noise = fract(52.9829189 * fract(dot(at.xy, vec2<f32>(0.06711056, 0.00583715))));
    let r = u.tan.z;
    var occ = 0.0;
    let count = u32(u.opt.x);
    for (var k = 0u; k < count; k = k + 1u) {
        let fk = f32(k);
        let ang = noise * 6.2831853 + fk * 2.3999632;
        let rad = sqrt((fk + 0.5) / u.opt.x);
        let up = sqrt(1.0 - rad * rad);
        let reach = mix(0.15, 1.0, fract(fk * 0.618034 + noise));
        let s = p + (t0 * cos(ang) * rad + t1 * sin(ang) * rad + n * up) * r * reach * reach;
        if (s.z <= u.size.z) {
            continue;
        }
        let ndc = vec2<f32>(s.x / (s.z * u.tan.x), s.y / (s.z * u.tan.y));
        let sp = vec2<f32>((ndc.x + 1.0) * 0.5 * u.size.x, (1.0 - ndc.y) * 0.5 * u.size.y);
        if (sp.x < 0.0 || sp.y < 0.0 || sp.x >= u.size.x || sp.y >= u.size.y) {
            continue;
        }
        let sz = view_z(load_d(vec2<i32>(sp)));
        // The scene in front of the sample point closes it in, when it is within reach of the pixel.
        let near = smoothstep(0.0, 1.0, r / max(abs(p.z - sz), 0.0001));
        occ = occ + select(0.0, near, sz < s.z - 0.02 * r);
    }
    // The share of the pixel that is not fog: F / 255 at its depth (the terrain program's linear F, held beyond its ends).
    let f = u.fog.z + (u.fog.w - u.fog.z) * (p.z - u.fog.x) / (u.fog.y - u.fog.x);
    let clear = clamp(f, min(u.fog.z, u.fog.w), max(u.fog.z, u.fog.w)) / 255.0;
    let ao = 1.0 - occ / u.opt.x * u.tan.w * clear;
    return AoOut(vec4<f32>(ao, ao, ao, 1.0), z);
}

// The occlusion smoothed as the full-size occlusion is, over the 5 x 5 pixels around the pixel, from the half-size values (each
// made at its 2 x 2 block's first pixel, 2t): the 5 x 5 box over the values blended linearly between the pixels they were made
// at. On each axis a value made 0, 1, 2 or 3 pixels from the pixel weighs 2, 2, 1.5 or 0.5 (`REACH`): from an even pixel the
// value of its own block and the two beside it (1.5, 2, 1.5), from an odd one the two either side of it and the next two out
// (0.5, 2, 2, 0.5), so the window is centred on the pixel either way. Each is taken when the pixel it was made at is of about
// this pixel's depth: a value is weighed by its own surface's depth, so an edge's other side never leaks in. None of about the
// same depth (a one-pixel wire on a block's second pixel): no shade. `saved`: each value's depth from the occlusion pass's second
// target (`fs_apply`, right after it), else from the depth buffer as it is now (`fs_mobies`: the moby runs drew into it since).
fn smoothed(q: vec2<i32>, saved: bool) -> f32 {
    let z0 = view_z(load_d(q));
    let last = (vec2<i32>(u.size.xy) - vec2<i32>(1)) / 2;
    // The values 3 pixels away or nearer: from (q - 2) / 2 to (q + 3) / 2, rounded down (an arithmetic shift, so the first
    // pixels' windows start before the picture, clamped to its first block, as the full-size box is clamped to its edge).
    let lo = (q - vec2<i32>(2)) >> vec2<u32>(1u);
    let hi = (q + vec2<i32>(3)) >> vec2<u32>(1u);
    var reach = REACH;
    var sum = 0.0;
    var wsum = 0.0;
    for (var y = lo.y; y <= hi.y; y = y + 1) {
        let wy = reach[abs(2 * y - q.y)];
        for (var x = lo.x; x <= hi.x; x = x + 1) {
            let t = clamp(vec2<i32>(x, y), vec2<i32>(0), last);
            var d: f32;
            if (saved) {
                d = textureLoad(zs, t, 0).r;
            } else {
                d = load_d(t * 2);
            }
            let w = reach[abs(2 * x - q.x)] * wy * select(0.0, 1.0, abs(view_z(d) - z0) < 0.05 * z0);
            sum = sum + textureLoad(occl, t, 0).r * w;
            wsum = wsum + w;
        }
    }
    return select(1.0, sum / wsum, wsum > 0.0);
}

// A half-size value's weight on one axis by its distance in pixels from the pixel (`smoothed`): the 5-pixel box over the
// linear blend between the values, sum over i in -2..2 of max(0, 1 - |i - d| / 2).
const REACH = array<f32, 4>(2.0, 2.0, 1.5, 0.5);

@fragment fn fs_apply(@builtin(position) at: vec4<f32>) -> @location(0) vec4<f32> {
    let q = vec2<i32>(at.xy);
    if (load_d(q) <= 0.0) {
        return vec4<f32>(1.0);
    }
    let ao = smoothed(q, true);
    return vec4<f32>(ao, ao, ao, 1.0);
}

// The mobies' own pixels (the mask's 0s).
@fragment fn fs_mobies(@builtin(position) at: vec4<f32>) -> @location(0) vec4<f32> {
    let q = vec2<i32>(at.xy);
    if (textureLoad(mask, q, 0).r > 0.5) {
        return vec4<f32>(1.0);
    }
    let ao = smoothed(q, false);
    return vec4<f32>(ao, ao, ao, 1.0);
}

// LOW: the quarter-size values (each made at 4t + 1) smoothed over the 3 x 3 around each (a tent, 1 2 1 on each axis), each
// taken when it is of about the value's own depth, as `smoothed` takes them; into a target of their own (`occl` the values).
@fragment fn fs_blur(@builtin(position) at: vec4<f32>) -> @location(0) vec4<f32> {
    let t = vec2<i32>(at.xy);
    let last = vec2<i32>(textureDimensions(occl)) - vec2<i32>(1);
    let z0 = view_z(textureLoad(zs, t, 0).r);
    var sum = 0.0;
    var wsum = 0.0;
    for (var y = -1; y <= 1; y = y + 1) {
        for (var x = -1; x <= 1; x = x + 1) {
            let n = clamp(t + vec2<i32>(x, y), vec2<i32>(0), last);
            let w = f32((2 - abs(x)) * (2 - abs(y))) * select(0.0, 1.0, abs(view_z(textureLoad(zs, n, 0).r) - z0) < 0.05 * z0);
            sum = sum + textureLoad(occl, n, 0).r * w;
            wsum = wsum + w;
        }
    }
    let ao = select(1.0, sum / wsum, wsum > 0.0);
    return vec4<f32>(ao, ao, ao, 1.0);
}

// LOW: the pixel's occlusion from the four smoothed quarter-size values around it, blended linearly by where it lies between the
// pixels they were made at (4t + 1), each taken when it is of about the pixel's depth (`saved`: its depth from the occlusion
// pass's target, else from the depth buffer as it is now, as `smoothed`); none: no shade.
fn upsampled(q: vec2<i32>, saved: bool) -> f32 {
    let z0 = view_z(load_d(q));
    let last = vec2<i32>(textureDimensions(occl)) - vec2<i32>(1);
    let s = (vec2<f32>(q) - vec2<f32>(1.0)) / 4.0;
    let t0 = vec2<i32>(floor(s));
    let f = s - floor(s);
    var sum = 0.0;
    var wsum = 0.0;
    for (var y = 0; y <= 1; y = y + 1) {
        for (var x = 0; x <= 1; x = x + 1) {
            let t = clamp(t0 + vec2<i32>(x, y), vec2<i32>(0), last);
            var d: f32;
            if (saved) {
                d = textureLoad(zs, t, 0).r;
            } else {
                d = load_d(t * 4 + vec2<i32>(1));
            }
            // A value beside the pixel but none of its own blend's weight is still taken where it is the only one of its depth.
            let wl = select(1.0 - f, f, vec2<bool>(x == 1, y == 1));
            let w = (wl.x * wl.y + 0.001) * select(0.0, 1.0, abs(view_z(d) - z0) < 0.05 * z0);
            sum = sum + textureLoad(occl, t, 0).r * w;
            wsum = wsum + w;
        }
    }
    return select(1.0, sum / wsum, wsum > 0.0);
}

@fragment fn fs_apply_low(@builtin(position) at: vec4<f32>) -> @location(0) vec4<f32> {
    let q = vec2<i32>(at.xy);
    if (load_d(q) <= 0.0) {
        return vec4<f32>(1.0);
    }
    let ao = upsampled(q, true);
    return vec4<f32>(ao, ao, ao, 1.0);
}

@fragment fn fs_mobies_low(@builtin(position) at: vec4<f32>) -> @location(0) vec4<f32> {
    let q = vec2<i32>(at.xy);
    if (textureLoad(mask, q, 0).r > 0.5) {
        return vec4<f32>(1.0);
    }
    let ao = upsampled(q, false);
    return vec4<f32>(ao, ao, ao, 1.0);
}
"#;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct AoU {
    /// The camera's tangents across and up, the radius and the strength.
    tan: [f32; 4],
    /// The fog's near and far view depths and F at them.
    fog: [f32; 4],
    /// The picture's width and height, the depth buffer's near and far planes.
    size: [f32; 4],
    /// The samples a pixel (the option's level), the pixels across a value's block (2 at HIGH, 4 at LOW) and two unused.
    opt: [f32; 4],
}

/// The samples a pixel at the option's levels low and high.
const SAMPLES: [f32; 2] = [8.0, 16.0];

pub(crate) struct Ao {
    occlude: wgpu::RenderPipeline,
    apply: wgpu::RenderPipeline,
    mobies: wgpu::RenderPipeline,
    /// LOW's (`fs_blur`, `fs_apply_low`, `fs_mobies_low`): the values at a quarter of the picture's size.
    blur: wgpu::RenderPipeline,
    apply_low: wgpu::RenderPipeline,
    mobies_low: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    /// The occlusion pass's group's occlusion, mask and depths, which it does not read (it writes the first and the depths): one
    /// texel, made once.
    blank: wgpu::TextureView,
}

/// A frame's occlusion between `begin` and `mobies`: the group the mobies' multiply reads (the occlusion, the depth, the mask).
pub(crate) struct AoFrame {
    group: wgpu::BindGroup,
    /// LOW's quarter-size values (`fs_mobies_low`).
    low: bool,
}

impl Ao {
    pub fn new(device: &wgpu::Device) -> Ao {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("ambient occlusion"), source: wgpu::ShaderSource::Wgsl(SHADER.into()) });
        let texture = |binding: u32, sample_type: wgpu::TextureSampleType| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture { sample_type, view_dimension: wgpu::TextureViewDimension::D2, multisampled: false },
            count: None,
        };
        let uniform = wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
            count: None,
        };
        let float = wgpu::TextureSampleType::Float { filterable: false };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor { label: Some("ambient occlusion"), entries: &[uniform, texture(1, wgpu::TextureSampleType::Depth), texture(2, float), texture(3, float), texture(4, float)] });
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: Some("ambient occlusion"), bind_group_layouts: &[Some(&layout)], immediate_size: 0 });
        let pipeline = |entry: &str, formats: &[wgpu::TextureFormat], blend: Option<wgpu::BlendState>| {
            let targets: Vec<Option<wgpu::ColorTargetState>> = formats.iter().map(|&format| Some(wgpu::ColorTargetState { format, blend, write_mask: wgpu::ColorWrites::ALL })).collect();
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(entry),
                layout: Some(&pl),
                vertex: wgpu::VertexState { module: &module, entry_point: Some("vs"), compilation_options: Default::default(), buffers: &[] },
                fragment: Some(wgpu::FragmentState { module: &module, entry_point: Some(entry), compilation_options: Default::default(), targets: &targets }),
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview_mask: None,
                cache: crate::pipelines::cache(),
            })
        };
        // The picture's colour times the occlusion; its alpha kept.
        let multiply = wgpu::BlendState {
            color: wgpu::BlendComponent { src_factor: wgpu::BlendFactor::Zero, dst_factor: wgpu::BlendFactor::Src, operation: wgpu::BlendOperation::Add },
            alpha: wgpu::BlendComponent { src_factor: wgpu::BlendFactor::Zero, dst_factor: wgpu::BlendFactor::One, operation: wgpu::BlendOperation::Add },
        };
        Ao {
            occlude: pipeline("fs_ao", &[wgpu::TextureFormat::R8Unorm, wgpu::TextureFormat::R32Float], None),
            apply: pipeline("fs_apply", &[wgpu::TextureFormat::Rgba8Unorm], Some(multiply)),
            mobies: pipeline("fs_mobies", &[wgpu::TextureFormat::Rgba8Unorm], Some(multiply)),
            blur: pipeline("fs_blur", &[wgpu::TextureFormat::R8Unorm], None),
            apply_low: pipeline("fs_apply_low", &[wgpu::TextureFormat::Rgba8Unorm], Some(multiply)),
            mobies_low: pipeline("fs_mobies_low", &[wgpu::TextureFormat::Rgba8Unorm], Some(multiply)),
            layout,
            blank: render_target(device, "ambient occlusion: unused", wgpu::TextureFormat::R8Unorm, (1, 1)),
        }
    }

    /// After the static world and the mobies' occluders (`mask`): the occlusion of the depth `depth` (Depth32FloatStencil8,
    /// made with TEXTURE_BINDING) from camera `cam` in fog `fog`, at the option's level `level` (1 low, 2 high), multiplies
    /// `target` (the native picture, `size` pixels). Returns what `mobies` needs.
    #[allow(clippy::too_many_arguments)]
    pub fn begin(&self, device: &wgpu::Device, enc: &mut wgpu::CommandEncoder, depth: &wgpu::Texture, mask: &wgpu::TextureView, target: &wgpu::TextureView, size: (u32, u32), cam: &crate::native::Camera, fog: &uyafmt::gameplay::Fog, near_far: (f32, f32), level: u8) -> AoFrame {
        use wgpu::util::DeviceExt;
        // LOW's values at a quarter of the picture's size (a value a 4 x 4 block), HIGH's at half (a 2 x 2 block): on a Steam Deck
        // (public issue #11) LOW's occlusion was a fifth of the GPU's picture, its full-size smoothing a third of that.
        let low = level == 1;
        let block = if low { 4 } else { 2 };
        let u = AoU { tan: [cam.tan[0], cam.tan[1], RADIUS, STRENGTH], fog: [fog.near, fog.far, fog.near_f, fog.far_f], size: [size.0 as f32, size.1 as f32, near_far.0, near_far.1], opt: [SAMPLES[level as usize - 1], block as f32, 0.0, 0.0] };
        let ub = device.create_buffer_init(&wgpu::util::BufferInitDescriptor { label: Some("ambient occlusion"), contents: bytemuck::bytes_of(&u), usage: wgpu::BufferUsages::UNIFORM });
        let half = (size.0.div_ceil(block), size.1.div_ceil(block));
        let ov = r8(device, "occlusion", half);
        let zv = render_target(device, "occlusion's depths", wgpu::TextureFormat::R32Float, half);
        // LOW: the values smoothed into a target of their own, which the multiplies read.
        let smooth = low.then(|| r8(device, "occlusion, smoothed", half));
        let dv = depth.create_view(&wgpu::TextureViewDescriptor { aspect: wgpu::TextureAspect::DepthOnly, ..Default::default() });
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("ambient occlusion"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: ub.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&dv) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(smooth.as_ref().unwrap_or(&ov)) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(mask) },
                wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(&zv) },
            ],
        });
        // The occlusion pass reads the depth and writes `ov` and `zv`, which its group must not bind: a group of its own with a
        // blank in the occlusion's, the mask's and the depths' places.
        let blank = &self.blank;
        let group_occlude = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("ambient occlusion, occlusion pass"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: ub.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&dv) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(blank) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(blank) },
                wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(blank) },
            ],
        });
        // Every texel of both is written: cleared, not loaded (a new texture loaded is filled with zeros first).
        {
            let clear = |view| Some(wgpu::RenderPassColorAttachment { view, depth_slice: None, resolve_target: None, ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::WHITE), store: wgpu::StoreOp::Store } });
            let mut p = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("ambient occlusion"),
                color_attachments: &[clear(&ov), clear(&zv)],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            p.set_pipeline(&self.occlude);
            p.set_bind_group(0, &group_occlude, &[]);
            p.draw(0..3, 0..1);
        }
        if let Some(sv) = &smooth {
            // The blur reads the values and their depths and writes `sv` (every texel: cleared, not loaded).
            let group_blur = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("ambient occlusion, smoothing"),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: ub.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&dv) },
                    wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&ov) },
                    wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(blank) },
                    wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(&zv) },
                ],
            });
            let mut p = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("ambient occlusion, smoothing"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment { view: sv, depth_slice: None, resolve_target: None, ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::WHITE), store: wgpu::StoreOp::Store } })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            p.set_pipeline(&self.blur);
            p.set_bind_group(0, &group_blur, &[]);
            p.draw(0..3, 0..1);
        }
        full_pass(enc, target, if low { &self.apply_low } else { &self.apply }, &group);
        AoFrame { group, low }
    }

    /// After the moby runs: the occlusion multiplies the mobies' own pixels of `target`.
    pub fn mobies(&self, enc: &mut wgpu::CommandEncoder, target: &wgpu::TextureView, f: &AoFrame) {
        full_pass(enc, target, if f.low { &self.mobies_low } else { &self.mobies }, &f.group);
    }
}

/// An R8 texture of the picture's `size` to render into and read.
fn r8(device: &wgpu::Device, label: &str, size: (u32, u32)) -> wgpu::TextureView {
    render_target(device, label, wgpu::TextureFormat::R8Unorm, size)
}

/// A texture of `format` and `size` to render into and read.
fn render_target(device: &wgpu::Device, label: &str, format: wgpu::TextureFormat, size: (u32, u32)) -> wgpu::TextureView {
    device
        .create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        })
        .create_view(&Default::default())
}

/// The mask of the mobies' occluders for pictures of `size`: the moby runs' opaque draws (`objects::Pipelines::draw_occluders`,
/// as `Cmd::Occluders` records them after the static world) write 0 into it, cleared to 1, and their depths into the picture's,
/// so the occlusion sees the mobies and knows their pixels.
pub(crate) fn mask(device: &wgpu::Device, size: (u32, u32)) -> wgpu::TextureView {
    r8(device, "moby occluders", size)
}

/// One full-screen triangle of `pipeline` into `view`, keeping what it holds.
fn full_pass(enc: &mut wgpu::CommandEncoder, view: &wgpu::TextureView, pipeline: &wgpu::RenderPipeline, group: &wgpu::BindGroup) {
    let mut p = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("ambient occlusion"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment { view, depth_slice: None, resolve_target: None, ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store } })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
    p.set_pipeline(pipeline);
    p.set_bind_group(0, group, &[]);
    p.draw(0..3, 0..1);
}
