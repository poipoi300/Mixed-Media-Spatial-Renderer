//! Arranging a set of media files into a 3D shape.
//!
//! Layout is a pure function of the controls: the same controls always
//! produce the same coordinates, which is what makes the Randomize button
//! reproducible from its seed rather than merely different each press.

/// Deterministic xorshift64*, so a seed reproduces a layout exactly. Matching
/// the generator style the viewer's performance harness already uses keeps
/// this crate dependency-free.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        // A zero state is a fixed point of xorshift, so it is nudged off it.
        Self(seed ^ 0x9E37_79B9_7F4A_7C15)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// Uniform in `[0, 1)`.
    pub fn unit(&mut self) -> f32 {
        (self.next_u64() >> 11) as f32 / (1u64 << 53) as f32
    }

    /// Uniform in `[-1, 1)`.
    pub fn signed_unit(&mut self) -> f32 {
        self.unit() * 2.0 - 1.0
    }

    /// Fisher-Yates, so every permutation is equally likely.
    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for index in (1..items.len()).rev() {
            let swap = (self.next_u64() % (index as u64 + 1)) as usize;
            items.swap(index, swap);
        }
    }
}

/// Seeds the generator from arbitrary text, so the seed control accepts a
/// word as readily as a number.
pub fn seed_from_text(text: &str) -> u64 {
    if let Ok(value) = text.trim().parse::<u64>() {
        return value;
    }
    // FNV-1a: short, well-distributed for short strings, no dependency.
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    Sphere,
    Cube,
    Ring,
    Spiral,
    /// Nested folders by where each file came from; see the folder layout.
    Folders,
}

impl Shape {
    pub const ALL: [Shape; 5] = [
        Shape::Sphere,
        Shape::Cube,
        Shape::Ring,
        Shape::Spiral,
        Shape::Folders,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Shape::Sphere => "sphere",
            Shape::Cube => "cube",
            Shape::Ring => "ring",
            Shape::Spiral => "spiral",
            Shape::Folders => "folders",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Shape::Sphere => "Sphere",
            Shape::Cube => "Cube",
            Shape::Ring => "Ring",
            Shape::Spiral => "Spiral",
            Shape::Folders => "Folders",
        }
    }

    pub fn detail(self) -> &'static str {
        match self {
            Shape::Sphere => "Fibonacci lattice, shell or solid",
            Shape::Cube => "cubic lattice, faces or solid",
            Shape::Ring => "single flat circle",
            Shape::Spiral => "rising helix",
            Shape::Folders => "nested by source, page and linked page",
        }
    }

    /// Whether this shape offers the surface/volume choice. A ring and a
    /// spiral are curves, with no interior to fill.
    pub fn has_fill(self) -> bool {
        matches!(self, Shape::Sphere | Shape::Cube)
    }

    /// What a fill means for this shape, or `None` where the shape has no
    /// fill choice.
    pub fn fill_detail(self, fill: Fill) -> Option<&'static str> {
        match (self, fill) {
            (Shape::Sphere, Fill::Surface) => Some("outer shell only"),
            (Shape::Sphere, Fill::Volume) => Some("nested shells filling the ball"),
            (Shape::Cube, Fill::Surface) => Some("the six faces"),
            (Shape::Cube, Fill::Volume) => Some("solid lattice, a grid"),
            (Shape::Ring | Shape::Spiral | Shape::Folders, _) => None,
        }
    }

    /// What each world axis means for this shape, shown on the viewer's
    /// gizmo. A shape has no dimensions, so these are its own axis names.
    pub fn axis_labels(self) -> [Option<String>; 3] {
        let labels = match self {
            Shape::Sphere => ["Longitude", "Latitude", "Depth"],
            Shape::Cube => ["Width", "Height", "Depth"],
            Shape::Ring => ["Ring X", "Ring Y", "Ring Z"],
            Shape::Spiral => ["Spiral X", "Rise", "Spiral Z"],
            Shape::Folders => ["Source", "Section", "Subsection"],
        };
        labels.map(|label| Some(label.to_owned()))
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|shape| shape.id() == id)
    }
}

/// Whether a solid shape is laid out as its hollow surface or filled through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fill {
    Surface,
    Volume,
}

impl Fill {
    pub const ALL: [Fill; 2] = [Fill::Surface, Fill::Volume];

    pub fn id(self) -> &'static str {
        match self {
            Fill::Surface => "surface",
            Fill::Volume => "volume",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Fill::Surface => "Surface",
            Fill::Volume => "Volume",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|fill| fill.id() == id)
    }
}

/// How the media files are laid out for one set of control values.
pub struct Layout {
    pub shape: Shape,
    /// Ignored by shapes without a fill choice (see [`Shape::has_fill`]).
    pub fill: Fill,
    pub radius: f32,
    pub jitter: bool,
    pub seed: u64,
}

impl Layout {
    /// Positions for `count` items of a geometric shape, in the order the
    /// caller holds them.
    ///
    /// Solid shapes list their surface first, so the images a `--limit`
    /// keeps when it truncates a catalog are the visible ones.
    ///
    /// Jitter is applied last and scaled to the shape's own size, so it
    /// loosens a lattice without turning it into noise.
    pub fn positions(&self, count: usize) -> Vec<[f32; 3]> {
        if count == 0 {
            return Vec::new();
        }
        let radius = self.radius;
        let mut positions: Vec<[f32; 3]> = match (self.shape, self.fill) {
            (Shape::Sphere, Fill::Surface) => (0..count)
                .map(|index| fibonacci_sphere_point(index, count, radius))
                .collect(),
            (Shape::Sphere, Fill::Volume) => sphere_volume_positions(count, radius),
            (Shape::Cube, fill) => cube_lattice_positions(count, radius, fill),
            (Shape::Ring, _) => (0..count)
                .map(|index| ring_point(index, count, radius))
                .collect(),
            (Shape::Spiral, _) => (0..count)
                .map(|index| spiral_point(index, count, radius))
                .collect(),
            (Shape::Folders, _) => unreachable!("folders are laid out from their levels"),
        };
        if self.jitter {
            let mut rng = Rng::new(self.seed ^ 0x5DEE_CE66_D1CE);
            let amount = radius * 0.04;
            for position in &mut positions {
                for axis in position.iter_mut() {
                    *axis += rng.signed_unit() * amount;
                }
            }
        }
        positions
    }
}

fn ring_point(index: usize, count: usize, radius: f32) -> [f32; 3] {
    let angle = std::f32::consts::TAU * index as f32 / count as f32;
    [angle.cos() * radius, 0.0, angle.sin() * radius]
}

fn spiral_point(index: usize, count: usize, radius: f32) -> [f32; 3] {
    let turns = 4.0;
    let progress = if count <= 1 {
        0.0
    } else {
        index as f32 / (count - 1) as f32
    };
    let angle = std::f32::consts::TAU * turns * progress;
    [
        angle.cos() * radius,
        (progress - 0.5) * radius * 2.0,
        angle.sin() * radius,
    ]
}

/// Point `index` of `count` on a sphere of `radius`, by Fibonacci lattice:
/// even coverage for any count, unlike a lat/long grid which crowds the poles.
fn fibonacci_sphere_point(index: usize, count: usize, radius: f32) -> [f32; 3] {
    let y = if count <= 1 {
        0.0
    } else {
        1.0 - 2.0 * index as f32 / (count - 1) as f32
    };
    let ring_radius = (1.0 - y * y).max(0.0).sqrt();
    let golden_angle = std::f32::consts::PI * (3.0 - 5.0_f32.sqrt());
    let theta = golden_angle * index as f32;
    [
        theta.cos() * ring_radius * radius,
        y * radius,
        theta.sin() * ring_radius * radius,
    ]
}

/// Fills a ball with concentric Fibonacci shells.
///
/// Shells are spaced about as far apart as neighbours on a shell, and each
/// takes a share of the points proportional to its area, so density is even
/// through the whole volume. The outermost shell sits on the surface, so a
/// Volume sphere is the Surface sphere with its interior filled in.
fn sphere_volume_positions(count: usize, radius: f32) -> Vec<[f32; 3]> {
    // Spacing that fits `count` points into the ball's volume.
    let spacing = radius * (4.0 * std::f32::consts::PI / (3.0 * count as f32)).cbrt();
    let shell_count = ((radius / spacing).round() as usize).clamp(1, count);
    let shell_radii: Vec<f32> = (1..=shell_count)
        .map(|shell| radius * shell as f32 / shell_count as f32)
        .collect();

    // Largest-remainder apportionment by area (r squared), so the counts sum
    // to exactly `count` rather than drifting by rounding.
    let area_total: f32 = shell_radii.iter().map(|r| r * r).sum();
    let quotas: Vec<f32> = shell_radii
        .iter()
        .map(|r| count as f32 * r * r / area_total)
        .collect();
    let mut shell_sizes: Vec<usize> = quotas.iter().map(|quota| quota.floor() as usize).collect();
    let remainder = |shell: usize| quotas[shell] - quotas[shell].floor();
    let mut by_remainder: Vec<usize> = (0..shell_count).collect();
    by_remainder.sort_by(|&left, &right| remainder(right).total_cmp(&remainder(left)));
    let assigned: usize = shell_sizes.iter().sum();
    for &shell in by_remainder.iter().take(count - assigned) {
        shell_sizes[shell] += 1;
    }

    // Outermost first, so the lowest slots, which a limit keeps when the
    // catalog is truncated, land on the visible surface.
    shell_radii
        .iter()
        .zip(&shell_sizes)
        .rev()
        .flat_map(|(&shell_radius, &size)| {
            (0..size).map(move |index| fibonacci_sphere_point(index, size, shell_radius))
        })
        .collect()
}

/// Places `count` items on one cubic lattice spanning `[-radius, radius]` on
/// every axis: its boundary cells for a surface, every cell for a volume.
///
/// Both fills share the lattice, so a Volume cube is the Surface cube with
/// its interior filled in — the same relationship the sphere fills have —
/// and every cell is distinct, so no two images can land on one spot. The
/// lattice is the smallest that fits `count`; its leftover cells are spread
/// evenly across it rather than all left at one end, which would empty the
/// last faces or layers of the cube.
fn cube_lattice_positions(count: usize, radius: f32, fill: Fill) -> Vec<[f32; 3]> {
    let side = cube_lattice_side(count, fill);
    let spacing = if side > 1 {
        radius * 2.0 / (side - 1) as f32
    } else {
        0.0
    };
    let center = (side - 1) as f32 / 2.0;
    // How many cells in from the nearest face; the surface is layer 0.
    let layer = |cell: &[usize; 3]| {
        cell.iter()
            .map(|&coordinate| coordinate.min(side - 1 - coordinate))
            .min()
            .unwrap_or(0)
    };

    let mut cells: Vec<[usize; 3]> = (0..side)
        .flat_map(|x| (0..side).flat_map(move |y| (0..side).map(move |z| [x, y, z])))
        .collect();
    if fill == Fill::Surface {
        cells.retain(|cell| layer(cell) == 0);
    }
    // Outermost layer first, as for the sphere; the sort is stable, so each
    // layer keeps its scan order.
    cells.sort_by_key(layer);

    let available = cells.len();
    (0..count)
        .map(|slot| {
            cells[slot * available / count].map(|coordinate| (coordinate as f32 - center) * spacing)
        })
        .collect()
}

/// Smallest lattice side whose cells, all of them or only the boundary ones,
/// can hold `count` items.
fn cube_lattice_side(count: usize, fill: Fill) -> usize {
    let capacity = |side: usize| match fill {
        Fill::Volume => side.pow(3),
        Fill::Surface => side.pow(3) - side.saturating_sub(2).pow(3),
    };
    let mut side = 1;
    while capacity(side) < count {
        side += 1;
    }
    side
}
