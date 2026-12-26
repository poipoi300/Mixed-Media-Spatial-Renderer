//! Geometry for video control strips.
//!
//! A strip is sized and positioned in screen space: a constant height in the
//! desktop's pixels, whatever the size of the interface, as wide as the part of its video's picture inside the window but
//! never too narrow to use, along the bottom of that part and centered on it.
//! It lies over a picture large enough for it and hangs under a smaller one,
//! so it never hides one. It lives in the world: it is placed on a
//! camera-facing plane just in front of the nearest visible point of its
//! video, scaled so one local unit is one window pixel. Other content in
//! front of the video therefore occludes the strip like any other geometry,
//! while the strip keeps a readable, screen-derived size at any distance.
//!
//! Strip-local space: x right, y up, origin at the strip's center, one unit
//! per window pixel; larger z is closer to the camera.
//!
//! While strips do not follow the view, a strip is instead fixed on its
//! video's picture ([`place_strip_on_picture`]): laid out as if the picture
//! showed at a set size on screen, it moves, turns and scales with the
//! picture alone.

use bevy::prelude::*;

/// Strip height, in window pixels.
pub(crate) const STRIP_HEIGHT: f32 = 40.0;
/// The play and speaker buttons with a timeline worth dragging between them.
const STRIP_MIN_WIDTH: f32 = 2.0 * (STRIP_PADDING + BUTTON_SIZE + STRIP_GAP) + TIMELINE_MIN_LENGTH;
const STRIP_MAX_WIDTH: f32 = 720.0;
/// Width the morph's strip looks for before it leaves the HUD's bottom row.
const MORPH_ROW_MIN_WIDTH: f32 = 340.0;
/// Room between a strip that lies over its picture and the picture's edges.
const STRIP_INSET: f32 = 6.0;
/// A strip hides at most this share of its picture's height. Over a picture
/// too short for that it hangs out below.
const STRIP_OVERLAY_SHARE: f32 = 0.25;
/// A strip hangs under its picture whole where the picture is this share of
/// its width wide, or less.
const STRIP_HANGING_WIDTH_SHARE: f32 = 0.6;
/// Closest a strip may come to a window edge.
const STRIP_WINDOW_MARGIN: f32 = 12.0;
/// Clip depth as a multiple of the camera's near plane; a hair beyond it so
/// clipped vertices are guaranteed to project.
const NEAR_PLANE_CLIP_MARGIN: f32 = 1.001;
/// Fraction of its video's nearest depth a strip is pulled toward the
/// camera, so the video itself never cuts into it.
const STRIP_DEPTH_PULL: f32 = 0.02;
/// Share of that depth strips are spread over, so none that overlap, as those
/// of small neighbors do, are at the same depth and flicker.
const STRIP_DEPTH_SPREAD: f32 = 0.01;
/// Closest a strip may come to the camera, as a multiple of the near plane.
const STRIP_MIN_DEPTH_NEAR_PLANES: f32 = 1.05;
/// A strip fixed on its picture is laid out as if the picture's longer side
/// showed this many pixels long.
const FIXED_STRIP_PICTURE_SIDE: f32 = 800.0;
/// How far in front of its picture a fixed strip stands, as a fraction of
/// the picture's longer half side, so the picture never cuts into it.
const FIXED_STRIP_LIFT: f32 = 0.02;

const STRIP_PADDING: f32 = 4.0;
const STRIP_GAP: f32 = 10.0;
/// Gap between the timeline and the time, clear of a knob at its end.
const TIME_GAP: f32 = 15.0;
/// Side of a button's pressable square; the strip's height is its other side.
const BUTTON_SIZE: f32 = 32.0;
/// Radius of the key drawn behind a button's icon.
pub(crate) const KEY_RADIUS: f32 = 15.0;
/// Side of the square a button's icon is drawn in.
pub(crate) const ICON_SIZE: f32 = 20.0;
/// Shortest timeline.
const TIMELINE_MIN_LENGTH: f32 = 84.0;
/// The time is shown where it leaves the timeline this long.
const TIMELINE_LABELED_LENGTH: f32 = 96.0;
/// The timeline is pressable over a thicker band than its drawn groove.
const TIMELINE_HIT_THICKNESS: f32 = 32.0;
/// Half the thickness of a slider's groove.
pub(crate) const GROOVE_RADIUS: f32 = 3.0;
pub(crate) const KNOB_RADIUS: f32 = 7.0;
/// Side of the pressable square around a knob.
const KNOB_HIT_SIZE: f32 = 20.0;
/// The volume popup: a vertical slider in a panel standing over the speaker
/// button. The button's pressable area reaches it across the gap, so the
/// pointer can move from one to the other without leaving the controls.
const VOLUME_POPUP_WIDTH: f32 = 34.0;
const VOLUME_POPUP_HEIGHT: f32 = 116.0;
const VOLUME_POPUP_PADDING: f32 = 17.0;
/// Gap between the strip and what stands on it.
const POPUP_GAP: f32 = 4.0;
/// Width of one character of the time. Every character takes the same, so
/// the time never jitters.
pub(crate) const CHARACTER_WIDTH: f32 = 8.0;
/// Room for the slash between the elapsed and the total time.
const TIME_SEPARATOR_WIDTH: f32 = 20.0;
const TIME_BUBBLE_HEIGHT: f32 = 26.0;
const TIME_BUBBLE_PADDING: f32 = 11.0;

/// Where a strip sits in the world and how wide it is on screen.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StripPlacement {
    /// Camera-facing, scaled so one local unit is one window pixel.
    pub transform: Transform,
    pub width: f32,
    /// What stands on the strip does so above it; below when the window's
    /// top edge leaves it no room there.
    pub popups_upward: bool,
    /// The strip is no wider than its picture.
    pub fits_picture: bool,
}

/// Places the strip for a video whose picture is the quad with
/// `half_extents` in `picture`'s local XY plane. `None` when no part of the
/// picture is both in front of the camera and inside the window, or when the
/// picture comes so close that no depth in front of it clears the near
/// plane — there the picture would cut through its own strip. Of strips with
/// their pictures equally far, one of higher `order`, in 0..1, is in front.
pub(crate) fn place_strip(
    camera: &Camera,
    camera_transform: &Transform,
    near: f32,
    picture: &Transform,
    half_extents: Vec2,
    window_size: Vec2,
    order: f32,
) -> Option<StripPlacement> {
    let viewport_size = camera.logical_viewport_size()?;
    let camera_pose = GlobalTransform::from(*camera_transform);
    let eye = camera_transform.translation;
    let forward = *camera_transform.forward();
    let corners = [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)].map(|(x, y)| {
        picture.transform_point(Vec3::new(x * half_extents.x, y * half_extents.y, 0.0))
    });
    let visible = clip_polygon_to_depth(&corners, eye, forward, near * NEAR_PLANE_CLIP_MARGIN);
    // The scene renders to an offscreen target stretched over the window.
    let viewport_per_window = viewport_size / window_size;
    let picture_rect = visible
        .iter()
        .filter_map(|point| camera.world_to_viewport(&camera_pose, *point).ok())
        .map(|point| point / viewport_per_window)
        .map(|point| Rect::from_corners(point, point))
        .reduce(|bounds, point| bounds.union(point))?;
    let strip = screen_strip(picture_rect, window_size)?;

    let nearest_depth = visible
        .iter()
        .map(|point| (*point - eye).dot(forward))
        .fold(f32::INFINITY, f32::min);
    let depth = nearest_depth * (1.0 - STRIP_DEPTH_PULL - STRIP_DEPTH_SPREAD * order);
    if depth < near * STRIP_MIN_DEPTH_NEAR_PLANES {
        return None;
    }
    let placement = place_on_plane(camera, camera_transform, window_size, strip, depth)?;
    Some(StripPlacement {
        fits_picture: strip.width() <= picture_rect.width(),
        ..placement
    })
}

/// A morph fills the view instead of occupying a single billboard.
pub(crate) fn place_morph_strip(
    camera: &Camera,
    camera_transform: &Transform,
    near: f32,
    window_size: Vec2,
    ui_scale: f32,
) -> Option<StripPlacement> {
    let strip = morph_strip(window_size, ui_scale)?;
    place_on_plane(
        camera,
        camera_transform,
        window_size,
        strip,
        near * STRIP_MIN_DEPTH_NEAR_PLANES,
    )
}

/// Use the space between the dock and gizmo. On narrow windows move
/// above both so the controls remain readable and accept the pointer. The
/// interface is `ui_scale` times the size of the window's pixels.
fn morph_strip(window: Vec2, ui_scale: f32) -> Option<Rect> {
    use spatial_viewer_ui::{hud_dock_rect, hud_gizmo_rect, hud_safe_frame, HUD_INSET};
    let interface = window / ui_scale;
    let scaled = |rect: Rect| Rect::from_corners(rect.min * ui_scale, rect.max * ui_scale);
    let mut area = scaled(hud_safe_frame(interface).inflate(-HUD_INSET));
    let dock = scaled(hud_dock_rect(interface));
    let gizmo = hud_gizmo_rect(interface).map(scaled);
    let left = dock.max.x + STRIP_WINDOW_MARGIN;
    let right = gizmo.map_or(area.max.x, |g| g.min.x - STRIP_WINDOW_MARGIN);
    if right - left >= MORPH_ROW_MIN_WIDTH {
        area.min.x = left;
        area.max.x = right;
    } else {
        area.max.y = gizmo.map_or(dock.min.y, |g| g.min.y.min(dock.min.y)) - STRIP_WINDOW_MARGIN;
    }
    // It lies in the free area itself, not over a picture.
    (!area.is_empty()).then(|| strip_in_area(area.inflate(STRIP_INSET)))
}

fn place_on_plane(
    camera: &Camera,
    camera_transform: &Transform,
    window_size: Vec2,
    strip: Rect,
    depth: f32,
) -> Option<StripPlacement> {
    let viewport_per_window = camera.logical_viewport_size()? / window_size;
    let camera_pose = GlobalTransform::from(*camera_transform);
    let eye = camera_transform.translation;
    let forward = *camera_transform.forward();
    let point_at_depth = |window_point: Vec2| {
        let ray = camera
            .viewport_to_world(&camera_pose, window_point * viewport_per_window)
            .ok()?;
        let along = ray.direction.dot(forward);
        (along > f32::EPSILON).then(|| {
            let distance = (depth - (ray.origin - eye).dot(forward)) / along;
            ray.origin + *ray.direction * distance
        })
    };
    let center = strip.center();
    let left = point_at_depth(Vec2::new(strip.min.x, center.y))?;
    let right = point_at_depth(Vec2::new(strip.max.x, center.y))?;
    let units_per_pixel = left.distance(right) / strip.width();
    Some(StripPlacement {
        transform: Transform {
            translation: point_at_depth(center)?,
            rotation: camera_transform.rotation,
            scale: Vec3::splat(units_per_pixel),
        },
        width: strip.width(),
        popups_upward: strip.min.y >= POPUP_GAP + VOLUME_POPUP_HEIGHT + STRIP_WINDOW_MARGIN,
        fits_picture: true,
    })
}

/// Places the strip for a video whose picture is the quad with
/// `half_extents` in `picture`'s local XY plane, fixed on the picture:
/// along its bottom edge as [`place_strip`] would put it were the picture's
/// longer side [`FIXED_STRIP_PICTURE_SIDE`] pixels on screen, whatever the
/// view.
pub(crate) fn place_strip_on_picture(picture: &Transform, half_extents: Vec2) -> StripPlacement {
    let longer_half_side = half_extents.max_element().max(f32::EPSILON);
    let pixels_per_unit = FIXED_STRIP_PICTURE_SIDE / (2.0 * longer_half_side);
    let picture_pixels = 2.0 * half_extents * pixels_per_unit;
    let strip = strip_in_area(Rect::from_corners(Vec2::ZERO, picture_pixels));
    // Picture pixels run y down from its top left corner, picture-local
    // units y up from its center.
    let center = strip.center();
    let local = Vec2::new(
        center.x - picture_pixels.x * 0.5,
        picture_pixels.y * 0.5 - center.y,
    ) / pixels_per_unit;
    StripPlacement {
        transform: Transform {
            translation: picture.transform_point(local.extend(longer_half_side * FIXED_STRIP_LIFT)),
            rotation: picture.rotation,
            scale: Vec3::splat(picture.scale.x / pixels_per_unit),
        },
        width: strip.width(),
        popups_upward: true,
        fits_picture: strip.width() <= picture_pixels.x,
    }
}

/// The window rectangle, in logical pixels with y down, of the strip of a
/// picture with on-screen bounds `picture_rect`. It belongs to the part of
/// the picture inside the window (short of its margin), and never leaves the
/// window itself. Its size and place follow the picture's edges
/// continuously: a picture that grows, shrinks or recedes, as a hovered one
/// does, moves its strip only with its edges. `None` when no part of the
/// picture is inside the window's margin.
fn screen_strip(picture_rect: Rect, window_size: Vec2) -> Option<Rect> {
    let window = Rect::from_corners(Vec2::ZERO, window_size).inflate(-STRIP_WINDOW_MARGIN);
    let area = picture_rect.intersect(window);
    if area.is_empty() {
        return None;
    }
    let strip = strip_in_area(area);
    // Only a strip wider than the window has no room to move.
    let room = (window.size() - strip.size()).max(Vec2::ZERO);
    let corner = strip.min.clamp(window.min, window.min + room);
    Some(Rect::from_corners(corner, corner + strip.size()))
}

/// The strip along the bottom of `area`, a picture's part on screen: over it
/// where it is large, under it where it is small, and in between by as much
/// as it is in between.
fn strip_in_area(area: Rect) -> Rect {
    let reach = STRIP_HEIGHT + STRIP_INSET;
    let overlay = ((area.width() / STRIP_MIN_WIDTH - STRIP_HANGING_WIDTH_SHARE)
        / (1.0 - STRIP_HANGING_WIDTH_SHARE))
        .min(area.height() * STRIP_OVERLAY_SHARE / reach)
        .clamp(0.0, 1.0);
    let width =
        (area.width() - 2.0 * STRIP_INSET * overlay).clamp(STRIP_MIN_WIDTH, STRIP_MAX_WIDTH);
    let top_center = Vec2::new(area.center().x, area.max.y - reach * overlay);
    Rect::from_corners(
        top_center - Vec2::X * (width * 0.5),
        top_center + Vec2::new(width * 0.5, STRIP_HEIGHT),
    )
}

/// Clips a convex 3D polygon to the half-space `(p - origin).dot(normal) >= 0`
/// (Sutherland–Hodgman against one plane).
pub(crate) fn clip_polygon_plane(polygon: &[Vec3], origin: Vec3, normal: Vec3) -> Vec<Vec3> {
    if polygon.is_empty() {
        return Vec::new();
    }
    let mut clipped = Vec::with_capacity(polygon.len() + 1);
    for (index, &current) in polygon.iter().enumerate() {
        let next = polygon[(index + 1) % polygon.len()];
        let current_depth = (current - origin).dot(normal);
        let next_depth = (next - origin).dot(normal);
        if current_depth >= 0.0 {
            clipped.push(current);
        }
        if (current_depth >= 0.0) != (next_depth >= 0.0) {
            let denom = current_depth - next_depth;
            if denom.abs() > 1e-12 {
                let crossing = (current_depth / denom).clamp(0.0, 1.0);
                clipped.push(current.lerp(next, crossing));
            }
        }
    }
    clipped
}

/// Clips a convex polygon to the half-space at least `min_depth` in front
/// of `eye` along `forward` (Sutherland–Hodgman against one plane).
fn clip_polygon_to_depth(polygon: &[Vec3], eye: Vec3, forward: Vec3, min_depth: f32) -> Vec<Vec3> {
    clip_polygon_plane(polygon, eye + forward * min_depth, forward)
}

/// Which way a slider runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SliderAxis {
    /// Left to right.
    Horizontal,
    /// Bottom to top.
    Vertical,
}

/// A slider in strip-local space: it runs `length` along `axis` from
/// `start`, where it reads 0, to where it reads 1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SliderSpan {
    pub start: Vec2,
    pub axis: SliderAxis,
    pub length: f32,
}

impl SliderSpan {
    pub(crate) fn at(&self, normalized: f32) -> Vec2 {
        let along = normalized.clamp(0.0, 1.0) * self.length;
        self.start
            + match self.axis {
                SliderAxis::Horizontal => Vec2::new(along, 0.0),
                SliderAxis::Vertical => Vec2::new(0.0, along),
            }
    }

    /// What it reads at `point`, or at its nearer end past either.
    pub(crate) fn reading(&self, point: Vec2) -> f32 {
        let from_start = point - self.start;
        let along = match self.axis {
            SliderAxis::Horizontal => from_start.x,
            SliderAxis::Vertical => from_start.y,
        };
        (along / self.length.max(f32::EPSILON)).clamp(0.0, 1.0)
    }
}

/// The named parts of a strip, for whoever draws it or points at it.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VideoStripPart {
    /// The whole strip.
    Panel,
    PlayPauseButton,
    /// The span the timeline is pressed and dragged on.
    TimelineTrack,
    TimelineKnob,
    SpeakerButton,
    /// Stands on the strip over the speaker button; a press anywhere on it
    /// sets the volume.
    VolumePopupPanel,
    /// The time under the pointer, over the knob of a dragged timeline.
    TimeBubble,
}

/// How a strip's width is shared, left to right: play/pause, the timeline,
/// the elapsed and the total time, the speaker button. The timeline takes
/// whatever the others leave. A strip too narrow for them all drops the
/// total time first and then the elapsed one; the volume slider never takes
/// any of the row.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
pub(crate) struct StripLayout {
    pub width: f32,
    /// Characters of the longest time the strip shows.
    pub time_characters: usize,
    /// There is a total time to show.
    pub has_total: bool,
    pub popups_upward: bool,
}

impl StripLayout {
    fn timeline_start(&self) -> f32 {
        -self.width * 0.5 + STRIP_PADDING + BUTTON_SIZE + STRIP_GAP
    }

    /// Where the row ends for all but the speaker button.
    fn row_end(&self) -> f32 {
        self.width * 0.5 - STRIP_PADDING - BUTTON_SIZE - STRIP_GAP
    }

    /// Width of one time.
    fn time_width(&self) -> f32 {
        self.time_characters as f32 * CHARACTER_WIDTH
    }

    /// Width the times take of the row, without the gap before them.
    fn times_width(&self) -> f32 {
        let room = self.row_end() - self.timeline_start() - TIME_GAP - TIMELINE_LABELED_LENGTH;
        let elapsed = self.time_width();
        let both = 2.0 * elapsed + TIME_SEPARATOR_WIDTH;
        if self.time_characters == 0 || room < elapsed {
            0.0
        } else if room < both || !self.has_total {
            elapsed
        } else {
            both
        }
    }

    /// Left edge of the elapsed time's slot, if the strip shows it.
    pub(crate) fn elapsed_time_x(&self) -> Option<f32> {
        let width = self.times_width();
        (width > 0.0).then(|| self.row_end() - width)
    }

    /// Left edge of the total time, if the strip shows it. The slash is in
    /// the middle of what separates it from the elapsed time.
    pub(crate) fn total_time_x(&self) -> Option<f32> {
        (self.times_width() > self.time_width()).then(|| self.row_end() - self.time_width())
    }

    pub(crate) fn separator_x(&self) -> Option<f32> {
        self.total_time_x()
            .map(|total| total - (TIME_SEPARATOR_WIDTH + CHARACTER_WIDTH) * 0.5)
    }

    pub(crate) fn timeline(&self) -> SliderSpan {
        let start = self.timeline_start();
        let end = self
            .elapsed_time_x()
            .map_or(self.row_end(), |time| time - TIME_GAP);
        SliderSpan {
            start: Vec2::new(start, 0.0),
            axis: SliderAxis::Horizontal,
            length: (end - start).max(0.0),
        }
    }

    /// The volume slider, silent at the bottom whichever way the popup
    /// opens.
    pub(crate) fn volume(&self) -> SliderSpan {
        let popup = self.region(VideoStripPart::VolumePopupPanel, 0.0);
        SliderSpan {
            start: Vec2::new(popup.center().x, popup.min.y + VOLUME_POPUP_PADDING),
            axis: SliderAxis::Vertical,
            length: VOLUME_POPUP_HEIGHT - 2.0 * VOLUME_POPUP_PADDING,
        }
    }

    /// Center of a face `height` tall that stands on the strip at `x`.
    fn standing(&self, x: f32, height: f32) -> Vec2 {
        let distance = STRIP_HEIGHT * 0.5 + POPUP_GAP + height * 0.5;
        Vec2::new(
            x,
            if self.popups_upward {
                distance
            } else {
                -distance
            },
        )
    }

    /// Where `part` is on a strip whose timeline reads `normalized_time`.
    pub(crate) fn region(&self, part: VideoStripPart, normalized_time: f32) -> Rect {
        let button = |side: f32, reach: f32| {
            let x = side * (self.width * 0.5 - STRIP_PADDING - BUTTON_SIZE * 0.5);
            Rect::from_center_size(
                Vec2::new(x, 0.0),
                Vec2::new(BUTTON_SIZE, STRIP_HEIGHT + 2.0 * reach),
            )
        };
        match part {
            VideoStripPart::Panel => {
                Rect::from_center_size(Vec2::ZERO, Vec2::new(self.width, STRIP_HEIGHT))
            }
            VideoStripPart::PlayPauseButton => button(-1.0, 0.0),
            VideoStripPart::SpeakerButton => button(1.0, POPUP_GAP),
            VideoStripPart::TimelineTrack => {
                let timeline = self.timeline();
                let size = Vec2::new(timeline.length, TIMELINE_HIT_THICKNESS);
                Rect::from_center_size(timeline.at(0.5), size)
            }
            VideoStripPart::TimelineKnob => Rect::from_center_size(
                self.timeline().at(normalized_time),
                Vec2::splat(KNOB_HIT_SIZE),
            ),
            VideoStripPart::VolumePopupPanel => {
                let speaker = button(1.0, 0.0).center().x;
                Rect::from_center_size(
                    self.standing(speaker, VOLUME_POPUP_HEIGHT),
                    Vec2::new(VOLUME_POPUP_WIDTH, VOLUME_POPUP_HEIGHT),
                )
            }
            VideoStripPart::TimeBubble => {
                let knob = self.timeline().at(normalized_time).x;
                Rect::from_center_size(
                    self.standing(knob, TIME_BUBBLE_HEIGHT),
                    Vec2::new(
                        self.time_width() + 2.0 * TIME_BUBBLE_PADDING,
                        TIME_BUBBLE_HEIGHT,
                    ),
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Vec2 = Vec2::new(1600.0, 1000.0);

    fn strip_of(video: Rect) -> Rect {
        screen_strip(video, WINDOW).expect("video is on screen")
    }

    fn assert_inside(strip: Rect, area: Rect) {
        let slack = 1e-3;
        let area = area.inflate(slack);
        assert!(
            area.contains(strip.min) && area.contains(strip.max),
            "{strip:?} in {area:?}"
        );
    }

    #[test]
    fn a_large_video_hosts_its_strip_along_its_bottom_edge() {
        let video = Rect::new(400.0, 200.0, 1000.0, 700.0);
        let strip = strip_of(video);
        assert_eq!(strip.max, video.max - STRIP_INSET);
        assert_eq!(strip.min.x, video.min.x + STRIP_INSET);
        assert_eq!(strip.height(), STRIP_HEIGHT);
    }

    #[test]
    fn a_video_overflowing_the_window_keeps_its_strip_on_screen() {
        let video = Rect::new(-400.0, -300.0, 2000.0, 1800.0);
        let strip = strip_of(video);
        let window = Rect::from_corners(Vec2::ZERO, WINDOW).inflate(-STRIP_WINDOW_MARGIN);
        assert_inside(strip, window);
        assert_eq!(strip.max.y, window.max.y - STRIP_INSET);
        assert_eq!(strip.width(), STRIP_MAX_WIDTH);
    }

    #[test]
    fn a_fixed_strip_sits_on_its_picture_bottom_edge_and_moves_with_it() {
        let half_extents = Vec2::new(1.0, 0.5625);
        let picture = Transform::from_translation(Vec3::new(3.0, 1.0, -2.0))
            .with_rotation(Quat::from_rotation_y(0.7))
            .with_scale(Vec3::splat(2.0));
        let placement = place_strip_on_picture(&picture, half_extents);
        // In picture-local space: just above the bottom edge, centered,
        // no wider than the picture and just in front of it.
        let local = picture
            .to_matrix()
            .inverse()
            .transform_point3(placement.transform.translation);
        let local_units_per_strip_unit = placement.transform.scale.x / picture.scale.x;
        let strip_bottom = local.y - STRIP_HEIGHT * 0.5 * local_units_per_strip_unit;
        let inset = STRIP_INSET * local_units_per_strip_unit;
        assert!((strip_bottom - inset + half_extents.y).abs() < 1e-4);
        assert!(local.x.abs() < 1e-4);
        assert!(local.z > 0.0);
        assert!(placement.width * local_units_per_strip_unit <= 2.0 * half_extents.x + 1e-4);
        assert_eq!(placement.transform.rotation, picture.rotation);

        let moved = picture.with_translation(Vec3::new(-5.0, 0.0, 4.0));
        let moved_placement = place_strip_on_picture(&moved, half_extents);
        let offset = moved.translation - picture.translation;
        assert!(
            (moved_placement.transform.translation - placement.transform.translation - offset)
                .length()
                < 1e-4
        );
    }

    #[test]
    fn the_morph_strip_clears_the_dock_and_gizmo() {
        for window in [
            Vec2::new(1440.0, 900.0),
            Vec2::new(800.0, 600.0),
            Vec2::new(420.0, 750.0),
        ] {
            for ui_scale in [0.75, 1.0, 2.0] {
                // The same interface, so a window that much larger.
                let strip = morph_strip(window * ui_scale, ui_scale).unwrap();
                assert_eq!(strip.height(), STRIP_HEIGHT);
                let strip = Rect::from_corners(strip.min / ui_scale, strip.max / ui_scale);
                assert_inside(strip, Rect::from_corners(Vec2::ZERO, window));
                assert!(strip
                    .intersect(spatial_viewer_ui::hud_dock_rect(window))
                    .is_empty());
                assert!(strip
                    .intersect(spatial_viewer_ui::hud_gizmo_rect(window).unwrap())
                    .is_empty());
            }
        }
    }

    #[test]
    fn a_small_video_has_a_full_size_strip_centered_under_it() {
        // A narrow portrait clip, a small square one, a flat one and a speck.
        for size in [(70.0, 124.0), (60.0, 60.0), (90.0, 20.0), (1.0, 2.0)] {
            let video = Rect::from_center_size(Vec2::new(700.0, 400.0), size.into());
            let strip = strip_of(video);
            assert_eq!(strip.size(), Vec2::new(STRIP_MIN_WIDTH, STRIP_HEIGHT));
            assert_eq!(strip.center().x, video.center().x);
            // It touches the picture and hides none of it.
            assert_eq!(strip.min.y, video.max.y);
        }
    }

    #[test]
    fn a_strip_never_hides_much_of_its_picture() {
        for width in (50..700).step_by(10) {
            for height in (50..700).step_by(10) {
                let size = Vec2::new(width as f32, height as f32);
                let video = Rect::from_center_size(WINDOW * 0.5, size);
                let hidden = strip_of(video).intersect(video);
                assert!(
                    hidden.height() <= size.y * STRIP_OVERLAY_SHARE + 1e-3,
                    "{size}"
                );
            }
        }
    }

    #[test]
    fn a_strip_moves_without_jumps_as_its_video_grows() {
        let corner = |side: f32, aspect: f32| {
            let size = Vec2::new(side, side * aspect);
            strip_of(Rect::from_center_size(WINDOW * 0.5, size)).min
        };
        for aspect in [16.0 / 9.0, 1.0, 9.0 / 16.0, 0.2] {
            let mut last = corner(100.0, aspect);
            for step in 1..500 {
                let next = corner(100.0 + step as f32, aspect);
                assert!(next.distance(last) < 2.5, "{aspect} at {step}");
                last = next;
            }
        }
    }

    #[test]
    fn a_strip_wider_than_its_video_stays_in_the_window() {
        let window = Rect::from_corners(Vec2::ZERO, WINDOW).inflate(-STRIP_WINDOW_MARGIN);
        for center in [Vec2::new(20.0, 500.0), Vec2::new(1590.0, 980.0)] {
            let strip = strip_of(Rect::from_center_size(center, Vec2::new(70.0, 124.0)));
            assert_inside(strip, window);
        }
    }

    #[test]
    fn a_partly_visible_video_centers_its_strip_on_the_visible_part() {
        let video = Rect::new(-2000.0, 200.0, 1000.0, 800.0);
        let strip = strip_of(video);
        assert_eq!(strip.center().x, (STRIP_WINDOW_MARGIN + 1000.0) * 0.5);
    }

    #[test]
    fn an_off_screen_video_has_no_strip() {
        let video = Rect::new(-500.0, 100.0, -100.0, 400.0);
        assert!(screen_strip(video, WINDOW).is_none());
    }

    #[test]
    fn clipping_keeps_only_the_part_in_front_of_the_near_plane() {
        // A quad straddling the eye, spanning depth -1..3 along -Z.
        let quad = [
            Vec3::new(-1.0, 0.0, 1.0),
            Vec3::new(1.0, 0.0, 1.0),
            Vec3::new(1.0, 0.0, -3.0),
            Vec3::new(-1.0, 0.0, -3.0),
        ];
        let clipped = clip_polygon_to_depth(&quad, Vec3::ZERO, Vec3::NEG_Z, 0.5);
        assert_eq!(clipped.len(), 4);
        assert!(clipped.iter().all(|point| -point.z >= 0.5 - 1e-5));
        assert!(clip_polygon_to_depth(&quad, Vec3::ZERO, Vec3::Z, 2.0).is_empty());
    }

    fn layout(width: f32, time_characters: usize) -> StripLayout {
        StripLayout {
            width,
            time_characters,
            has_total: true,
            popups_upward: true,
        }
    }

    #[test]
    fn a_narrow_strip_drops_the_total_time_and_then_the_elapsed_one() {
        for characters in [4, 5, 7] {
            let mut shown = Vec::new();
            for width in STRIP_MIN_WIDTH as usize..STRIP_MAX_WIDTH as usize {
                let layout = layout(width as f32, characters);
                let times = (
                    layout.elapsed_time_x().is_some(),
                    layout.total_time_x().is_some(),
                );
                if shown.last() != Some(&times) {
                    shown.push(times);
                }
                // The buttons and the timeline are always there to press.
                let timeline = layout.timeline();
                assert!(timeline.length >= TIMELINE_MIN_LENGTH - 1e-3);
                let row = [
                    layout.region(VideoStripPart::PlayPauseButton, 0.0),
                    layout.region(VideoStripPart::TimelineTrack, 0.0),
                    layout.region(VideoStripPart::SpeakerButton, 0.0),
                ];
                for [left, right] in [[row[0], row[1]], [row[1], row[2]]] {
                    assert!(left.max.x + KNOB_RADIUS < right.min.x, "{width}");
                }
                assert!(row[0].min.x >= -layout.width * 0.5);
                assert!(row[2].max.x <= layout.width * 0.5);
                if let (Some(elapsed), Some(total)) =
                    (layout.elapsed_time_x(), layout.total_time_x())
                {
                    assert!(timeline.at(1.0).x + KNOB_RADIUS < elapsed);
                    assert!(elapsed + layout.time_width() < layout.separator_x().unwrap());
                    assert!(total + layout.time_width() < row[2].min.x);
                }
            }
            assert_eq!(shown, [(false, false), (true, false), (true, true)]);
        }
    }

    #[test]
    fn the_volume_slider_stands_on_the_strip_over_the_speaker_and_rises() {
        for popups_upward in [true, false] {
            let layout = StripLayout {
                popups_upward,
                ..layout(STRIP_MIN_WIDTH, 4)
            };
            let speaker = layout.region(VideoStripPart::SpeakerButton, 0.0);
            let popup = layout.region(VideoStripPart::VolumePopupPanel, 0.0);
            assert_eq!(popup.center().x, speaker.center().x);
            // The pointer never leaves the controls between the two.
            if popups_upward {
                assert_eq!(popup.min.y, speaker.max.y);
            } else {
                assert_eq!(popup.max.y, speaker.min.y);
            }
            let volume = layout.volume();
            assert!(volume.at(1.0).y > volume.at(0.0).y);
            assert!(popup.contains(volume.at(0.0)) && popup.contains(volume.at(1.0)));
            assert!((volume.reading(volume.at(0.3)) - 0.3).abs() < 1e-4);
        }
    }

    #[test]
    fn the_time_bubble_stands_over_the_knob() {
        let layout = layout(300.0, 5);
        for time in [0.0, 0.3, 1.0] {
            let bubble = layout.region(VideoStripPart::TimeBubble, time);
            assert_eq!(bubble.center().x, layout.timeline().at(time).x);
            assert!(bubble.min.y > layout.region(VideoStripPart::Panel, time).max.y);
        }
    }
}
