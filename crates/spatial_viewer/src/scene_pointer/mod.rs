//! The one owner of the pointer over the 3D scene, decided once per frame.
//!
//! Everything in the world the pointer can be on offers itself, and
//! [`ScenePointer`] tells who has the pointer, in this order:
//!
//! 1. Nobody, while a fullscreen modal is open or the pointer is elsewhere.
//! 2. Whoever got the press still held, wherever the pointer went since, up
//!    to and including the frame of its release, or until what it is on is
//!    hidden or gone. Looking around with the right button leaves the pointer
//!    where that press has it.
//! 3. The interface: a HUD panel, or an open context menu. A menu of the
//!    Discover panel in the world is on that panel, so the panel's content
//!    has the pointer for it, and the rest of the scene stays quiet.
//! 4. The axis gizmo in its corner, which is drawn over the scene.
//! 5. An arrow of the translate gizmo, which is drawn over the scene too.
//! 6. The nearest thing drawn in the scene ([`PointerLayer::Scene`]).
//! 7. Empty space.
//!
//! The gizmos have no menu of their own and cover what they belong to, so a
//! right-click is told as one on what is behind them. (The Discover panel only
//! takes one where it has the pointer itself.)
//!
//! A frame has at most one press or release, with the pointer where it was
//! then: the viewer reads its input that way
//! ([`InputFramesPlugin`]), here and everywhere else.
//!
//! Systems that act on the pointer only read the result: who is hovered, who
//! was pressed, what the wheel turned over, who was right-clicked. None casts
//! a ray at the scene, reads the left button or the wheel, or asks what else
//! is under the pointer; a test in this module fails when one does.
//!
//! # Adding a surface
//!
//! A flat thing in the world needs one component, [`PointerSurface`], listing
//! its regions in its own plane. It then takes the pointer from what is
//! behind it, and its owner asks [`ScenePointer::on`] about it. Its
//! [`Region::Handle`] moves it, when it is a
//! [`Placeable`](crate::manual_spacing::Placeable) as well. Anything else
//! offers itself from a system in [`ScenePointerSystems::Offer`], which also
//! tells whether what a press holds is still there
//! ([`PointerOffers::keep_held`]).
//!
//! # When
//!
//! In `PreUpdate`, once the interface, this frame's input and the keys that
//! open menus are settled, so every system of `Update` sees the same answer.
//! The ray goes through the camera and every pose as they were last drawn,
//! which is what the user points at.

mod look;
mod offers;
mod press;
#[cfg(test)]
mod tests;

use bevy::camera::{Camera, RenderTarget};
use bevy::ecs::system::SystemParam;
use bevy::input::mouse::MouseWheel;
use bevy::prelude::*;
use bevy::ui::{ComputedNode, ComputedUiTargetCamera, UiGlobalTransform};
use bevy::window::{CursorOptions, PrimaryWindow};
use spatial_viewer_ui::discovery_panel::review::DOUBLE_CLICK_SECONDS;
use spatial_viewer_ui::{
    ContextMenuRootMarker, InputFrames, InputFramesPlugin, PanelButton, PauseMenuState,
    RenderResolutionSettings, UiInputCapture, UiInputCaptureSystems, WorldRightClick,
};

use crate::discover_world::DiscoverGalleryBillboard;
use crate::folders::FolderKey;
use crate::live_windows::LivePassthrough;
use crate::{cursor_to_render_target_position, FlyCamera};

pub(crate) use look::{manage_right_drag_cursor, view_center, RightDragCursorState};
pub(crate) use offers::{nearest_picture_hit, BillboardHit};
use press::{Aim, Clicked, Press, PressInput, PressPhase};

/// Raw mouse motion (device pixels) a press must gather before it is a drag;
/// below this it is a click.
pub(crate) const DRAG_MOTION_THRESHOLD: f32 = 4.0;

/// The steps of [`ScenePointerPlugin`], in `PreUpdate`, in this order.
#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ScenePointerSystems {
    /// Tells a look-drag from a right-click, and finds where the pointer is.
    Aim,
    /// Everything offers itself where the ray meets it.
    Offer,
    /// Picks the owner.
    Resolve,
    /// Owners that feed another input system (the Discover panel, live
    /// windows, plugins) pass the result on.
    Deliver,
}

pub(crate) struct ScenePointerPlugin;

impl Plugin for ScenePointerPlugin {
    fn build(&self, app: &mut App) {
        app.add_plugins(InputFramesPlugin)
            .init_resource::<ScenePointer>()
            .init_resource::<PointerOffers>()
            .init_resource::<RightDragCursorState>()
            .add_message::<WorldRightClick>()
            .configure_sets(
                PreUpdate,
                (
                    ScenePointerSystems::Aim,
                    ScenePointerSystems::Offer,
                    ScenePointerSystems::Resolve,
                    ScenePointerSystems::Deliver,
                )
                    .chain()
                    .after(bevy::input::InputSystems)
                    .after(UiInputCaptureSystems)
                    .after(spatial_viewer_ui::update_control_input_state),
            )
            .add_systems(
                PreUpdate,
                (
                    (manage_right_drag_cursor, aim_scene_pointer)
                        .chain()
                        .in_set(ScenePointerSystems::Aim),
                    (
                        offers::offer_surfaces,
                        offers::offer_catalog,
                        crate::manual_spacing::offer_translate_gizmo,
                        crate::axis_gizmo::offer_axis_gizmo,
                    )
                        .in_set(ScenePointerSystems::Offer),
                    resolve_scene_pointer.in_set(ScenePointerSystems::Resolve),
                    (tell_interface, keep_drawing).in_set(ScenePointerSystems::Deliver),
                ),
            );
    }
}

/// What the pointer can be on in the scene. Of two at the same distance, the
/// lesser is on top: surfaces lie on what they touch, a folder's tag lies on
/// its pictures, and a plugin's primitives give way to what the viewer shows.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum PointerTarget {
    /// The orientation gizmo in the corner of the view.
    AxisGizmo,
    /// An arrow of the translate gizmo, by its axis.
    TranslateGizmo(usize),
    /// An entity with a [`PointerSurface`].
    Surface(Entity),
    /// A folder: its closed cube ([`Region::Content`]), its tag
    /// ([`Region::Handle`]) or its close icon ([`Region::Control`]).
    Folder(FolderKey),
    /// A picture or video, by its image id.
    Picture(usize),
    /// An interactive primitive of a viewer plugin.
    PluginPrimitive { module_key: String, prim_id: u32 },
}

/// Which part of a target the pointer is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Region {
    /// What the target shows, or an application's own content.
    Content,
    /// Moves the target.
    Handle,
    /// A button or a slider on it.
    Control,
    /// A side or corner that resizes it: outward along x and y, each -1, 0
    /// or 1.
    Edge(IVec2),
}

/// Where the pointer's ray meets a target.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PointerHit {
    pub(crate) target: PointerTarget,
    pub(crate) region: Region,
    /// Along the ray, in world units.
    pub(crate) distance: f32,
    /// The point, in the world.
    pub(crate) point: Vec3,
    /// The point in the target's own plane, for a flat one. While a press on
    /// a surface is held, this and `point` follow the pointer over the whole
    /// plane, past the surface's edges.
    pub(crate) local: Vec2,
}

/// Who has the pointer.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum PointerOwner {
    /// Nothing: a fullscreen modal is open, or the pointer is elsewhere.
    #[default]
    Nobody,
    /// The interface drawn over the scene.
    Interface,
    /// Something in the scene.
    Target(PointerHit),
    /// The scene, where nothing in it is under the pointer.
    Space,
}

impl PointerOwner {
    pub(crate) fn target(&self) -> Option<&PointerHit> {
        match self {
            Self::Target(hit) => Some(hit),
            _ => None,
        }
    }

    /// Where it is on `surface`, if it is.
    pub(crate) fn on(&self, surface: Entity) -> Option<&PointerHit> {
        self.target()
            .filter(|hit| hit.target == PointerTarget::Surface(surface))
    }
}

/// What a target is drawn over, topmost first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum PointerLayer {
    /// The axis gizmo's corner of the view.
    Corner,
    /// The translate gizmo, over the whole scene.
    Gizmo,
    /// In the scene, where the nearest is on top.
    Scene,
}

/// Flat regions that take the pointer, in the entity's local XY plane. Where
/// regions overlap, the one added first is on top.
#[derive(Component, Clone, Debug, Default, PartialEq)]
pub(crate) struct PointerSurface(Vec<(Region, RegionShape)>);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum RegionShape {
    Rect(Rect),
    Disc { center: Vec2, radius: f32 },
}

impl PointerSurface {
    /// One region over a unit quad, which its entity's scale sizes.
    #[cfg(test)]
    pub(crate) fn quad(region: Region) -> Self {
        Self::default().with(
            region,
            RegionShape::Rect(Rect::from_center_size(Vec2::ZERO, Vec2::ONE)),
        )
    }

    /// Adds a region under the ones there are.
    pub(crate) fn with(mut self, region: Region, shape: RegionShape) -> Self {
        self.0.push((region, shape));
        self
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Every region and the box around it, topmost first.
    pub(crate) fn boxes(&self) -> impl Iterator<Item = (Region, Rect)> + '_ {
        self.0.iter().map(|(region, shape)| match *shape {
            RegionShape::Rect(rect) => (*region, rect),
            RegionShape::Disc { center, radius } => (
                *region,
                Rect::from_center_half_size(center, Vec2::splat(radius)),
            ),
        })
    }

    /// The rectangle of its first `region`, if that is one.
    pub(crate) fn rect_of(&self, region: Region) -> Option<Rect> {
        self.0.iter().find_map(|(of, shape)| match *shape {
            RegionShape::Rect(rect) if *of == region => Some(rect),
            _ => None,
        })
    }

    pub(crate) fn region_at(&self, point: Vec2) -> Option<Region> {
        self.0
            .iter()
            .find(|(_, shape)| match *shape {
                RegionShape::Rect(rect) => rect.contains(point),
                RegionShape::Disc { center, radius } => center.distance(point) <= radius,
            })
            .map(|(region, _)| *region)
    }
}

/// What offered itself for the pointer this frame.
#[derive(Resource, Default)]
pub(crate) struct PointerOffers {
    cursor: Option<Vec2>,
    ray: Option<Ray3d>,
    offered: Vec<(PointerLayer, PointerHit)>,
    claim: Option<PointerHit>,
    /// What a press holds, until whoever offers it tells that it is still
    /// there.
    held: Option<PointerTarget>,
    /// The surface an open menu is on: only its content can have the pointer.
    menu_on: Option<Entity>,
}

impl PointerOffers {
    /// The ray to meet, as origin and direction; `None` when nothing in the
    /// scene can have the pointer anyway.
    pub(crate) fn ray(&self) -> Option<(Vec3, Vec3)> {
        self.ray.map(|ray| (ray.origin, *ray.direction))
    }

    /// Where the pointer is on the view, in logical pixels, when the scene
    /// can have it.
    pub(crate) fn cursor(&self) -> Option<Vec2> {
        self.cursor
    }

    pub(crate) fn offer(&mut self, layer: PointerLayer, hit: PointerHit) {
        self.offered.push((layer, hit));
    }

    /// Lets a press go on holding its target where that `is_there` to be
    /// pointed at, wherever the pointer is by now. Whoever makes offers says
    /// so of its own targets, or the press ends.
    pub(crate) fn keep_held(&mut self, is_there: impl FnOnce(&PointerTarget) -> bool) {
        self.held.take_if(|held| is_there(held));
    }

    /// Takes the pointer whatever is under it, for a target that holds it by
    /// a press the viewer does not see.
    pub(crate) fn claim(&mut self, hit: PointerHit) {
        self.claim = Some(hit);
    }

    /// The topmost of the offers in `layers`: by layer, then the nearest,
    /// then by the order of [`PointerTarget`].
    fn topmost(&self, layers: impl Fn(PointerLayer) -> bool) -> Option<&PointerHit> {
        self.offered
            .iter()
            .filter(|(layer, _)| layers(*layer))
            .min_by(|(left_layer, left), (right_layer, right)| {
                left_layer
                    .cmp(right_layer)
                    .then(left.distance.total_cmp(&right.distance))
                    .then_with(|| left.target.cmp(&right.target))
            })
            .map(|(_, hit)| hit)
    }
}

/// Who has the pointer over the scene this frame, and what it did.
#[derive(Resource, Default)]
pub(crate) struct ScenePointer {
    /// Where the pointer is for whoever has it.
    aim: Aim,
    /// Where the window's cursor is, or the crosshair.
    free: Aim,
    /// The camera as last drawn from.
    view: Transform,
    owner: PointerOwner,
    press: Option<Press>,
    /// The last click on something in the scene, and when its press came,
    /// while a second one would make it a double-click.
    last_click: Option<(Clicked, f64)>,
    double_clicked: Option<PointerTarget>,
    right_clicked: Option<PointerOwner>,
    /// This frame's wheel events, in notches, upward positive.
    wheel: Vec<f32>,
}

impl ScenePointer {
    /// Nothing in the scene has it, or did anything with it, this frame. A
    /// press still held ends where it was, as no click.
    fn take_away(&mut self) {
        self.owner = PointerOwner::Nobody;
        self.last_click = None;
        self.double_clicked = None;
        self.right_clicked = None;
        self.wheel.clear();
        match &mut self.press {
            Some(press) => press.let_go(),
            None => self.aim = self.free,
        }
    }

    /// The pointer on the view, in logical window pixels: the crosshair
    /// while the user looks around, and the system's pointer while the view
    /// lets it through to a live window.
    ///
    /// Whoever holds a press has no pointer, here and in the frames of
    /// reference below, while the user looks around, and so nothing held
    /// moves by that. Afterwards the pointer goes on from the place it had.
    pub(crate) fn cursor(&self) -> Option<Vec2> {
        self.aim.cursor
    }

    /// The same in pixels of the scene's render target.
    pub(crate) fn render_position(&self) -> Option<Vec2> {
        self.aim.render_position
    }

    /// The pointer's ray through the scene as last drawn: origin and
    /// direction.
    pub(crate) fn ray(&self) -> Option<(Vec3, Vec3)> {
        self.aim.ray.map(|ray| (ray.origin, *ray.direction))
    }

    /// The direction of the pointer's ray in the view's own frame, which is
    /// the same whatever the pose of the camera.
    pub(crate) fn view_ray(&self) -> Option<Vec3> {
        self.aim.view_ray
    }

    /// The pointer's ray from where the camera is now, for placing things
    /// without trailing a moving view.
    pub(crate) fn ray_from(&self, camera: &Transform) -> Option<(Vec3, Vec3)> {
        Some((camera.translation, camera.rotation * self.view_ray()?))
    }

    /// The camera's pose the ray goes through the scene from: as last drawn,
    /// before anything turned it this frame.
    pub(crate) fn view(&self) -> &Transform {
        &self.view
    }

    pub(crate) fn owner(&self) -> &PointerOwner {
        &self.owner
    }

    /// What in the scene has the pointer.
    pub(crate) fn target(&self) -> Option<&PointerHit> {
        self.owner.target()
    }

    /// Where the pointer is on `surface`, if that has it.
    pub(crate) fn on(&self, surface: Entity) -> Option<&PointerHit> {
        self.owner.on(surface)
    }

    /// Who the select action was pressed on this frame.
    pub(crate) fn pressed(&self) -> Option<&PointerOwner> {
        self.press
            .as_ref()
            .filter(|press| press.phase == PressPhase::Began && press.selects)
            .map(|press| &press.owner)
    }

    /// What the interface's button does with what has the pointer.
    pub(crate) fn panel_button(&self) -> PanelButton {
        self.press
            .as_ref()
            .map_or(PanelButton::Up, Press::panel_button)
    }

    /// A press is held; its owner keeps the pointer.
    pub(crate) fn holds(&self) -> bool {
        self.press
            .as_ref()
            .is_some_and(|press| press.phase != PressPhase::Ended)
    }

    /// A press ended this frame, and its owner had the pointer until now.
    pub(crate) fn ended(&self) -> bool {
        self.press
            .as_ref()
            .is_some_and(|press| press.phase == PressPhase::Ended)
    }

    /// The press held moved far enough to be a drag.
    pub(crate) fn drags(&self) -> bool {
        self.press
            .as_ref()
            .is_some_and(|press| press.travelled >= DRAG_MOTION_THRESHOLD)
    }

    /// A press ended this frame as a click: quick and motionless, and with the
    /// view and the wheel unturned.
    pub(crate) fn clicked(&self) -> bool {
        self.ended() && self.is_click()
    }

    /// The press held would be a click, were it let go of now.
    pub(crate) fn may_click(&self) -> bool {
        self.holds() && self.is_click()
    }

    fn is_click(&self) -> bool {
        self.press.as_ref().is_some_and(|press| press.is_click)
    }

    /// What in the scene was double-clicked, on the frame its second click
    /// ends. Each of the two is a click of its own as well, and the first is
    /// not held back to wait for the second. The arrows of the translate
    /// gizmo, which the first may bring up right there, are not in the way.
    pub(crate) fn double_clicked(&self) -> Option<&PointerTarget> {
        self.double_clicked.as_ref()
    }

    /// Takes in the press that ended this frame, as the first or the second
    /// click of a double-click or as neither.
    fn follow_clicks(&mut self) {
        let previous = self.last_click.take();
        let click = self.press.as_ref().and_then(Press::plain_click);
        let Some((on, since)) = click else {
            return;
        };
        let is_second = |(first_on, first)| first_on == on && since - first <= DOUBLE_CLICK_SECONDS;
        if previous.is_some_and(is_second) {
            self.double_clicked = Some(on.0);
        } else {
            self.last_click = Some((on, since));
        }
    }

    /// Who was right-clicked this frame: a right press released before it
    /// became a look-drag.
    pub(crate) fn right_clicked(&self) -> Option<&PointerOwner> {
        self.right_clicked.as_ref()
    }

    /// This frame's wheel, in notches, upward positive.
    pub(crate) fn wheel(&self) -> f32 {
        self.wheel.iter().sum()
    }

    /// This frame's wheel events, when nothing under the pointer scrolls: it
    /// is over the scene itself, or over something that has no use for them.
    pub(crate) fn free_wheel(&self) -> &[f32] {
        let scrolls = match &self.owner {
            PointerOwner::Nobody | PointerOwner::Interface => true,
            PointerOwner::Space => false,
            PointerOwner::Target(hit) => match hit.target {
                PointerTarget::PluginPrimitive { .. } => true,
                PointerTarget::Surface(_) => hit.region == Region::Content,
                PointerTarget::AxisGizmo
                | PointerTarget::TranslateGizmo(_)
                | PointerTarget::Picture(_)
                | PointerTarget::Folder(_) => false,
            },
        };
        if scrolls {
            &[]
        } else {
            &self.wheel
        }
    }
}

#[cfg(test)]
impl ScenePointer {
    /// Holds a press on `target`, begun before this frame at `cursor`.
    pub(crate) fn hold_for_test(
        &mut self,
        target: PointerTarget,
        dragging: bool,
        cursor: Option<Vec2>,
    ) {
        let owner = PointerOwner::Target(PointerHit {
            target,
            region: Region::Handle,
            distance: 1.0,
            point: Vec3::ZERO,
            local: Vec2::ZERO,
        });
        let aim = Aim {
            cursor,
            ..default()
        };
        let by = spatial_viewer_ui::Input::INTERFACE;
        let mut press = Press::new(owner, by, aim, &Transform::IDENTITY);
        press.phase = PressPhase::Held;
        press.travelled = if dragging { DRAG_MOTION_THRESHOLD } else { 0.0 };
        press.is_click = !dragging;
        self.press = Some(press);
    }
}

/// The view the pointer is over.
#[derive(SystemParam)]
struct PointerView<'w, 's> {
    render_resolution: Option<Res<'w, RenderResolutionSettings>>,
    passthrough: Option<Res<'w, LivePassthrough>>,
    right_drag: Res<'w, RightDragCursorState>,
    window: Query<'w, 's, (&'static Window, Option<&'static CursorOptions>), With<PrimaryWindow>>,
    camera: Query<
        'w,
        's,
        (
            &'static Camera,
            &'static GlobalTransform,
            &'static Transform,
        ),
        With<FlyCamera>,
    >,
}

/// Logical pointer position on the view's window. While the window lets the
/// pointer through to a live window it gets no pointer events, so the
/// system's pointer is read instead.
fn host_cursor_position(
    window: &Window,
    options: Option<&CursorOptions>,
    passthrough: Option<&LivePassthrough>,
) -> Option<Vec2> {
    if options.is_none_or(|options| options.hit_test) {
        return window.cursor_position();
    }
    let [x, y] = passthrough?.session()?.pointer_on_host()?;
    let cursor = Vec2::new(x as f32, y as f32) / window.scale_factor();
    Rect::from_corners(Vec2::ZERO, window.size())
        .contains(cursor)
        .then_some(cursor)
}

/// The interface as it is drawn, for when the window gets no pointer events.
#[derive(SystemParam)]
struct DrawnInterface<'w, 's> {
    nodes: Query<
        'w,
        's,
        (
            &'static ComputedNode,
            &'static UiGlobalTransform,
            &'static InheritedVisibility,
            &'static ComputedUiTargetCamera,
        ),
        With<Interaction>,
    >,
    cameras: Query<'w, 's, &'static RenderTarget>,
}

impl DrawnInterface<'_, '_> {
    /// Whether anything in the window itself takes the pointer at `point`, in
    /// physical pixels. The Discover panel's own interface is elsewhere.
    fn is_at(&self, point: Vec2) -> bool {
        self.nodes.iter().any(|(node, pose, visible, camera)| {
            visible.get()
                && node.contains_point(*pose, point)
                && camera
                    .get()
                    .and_then(|camera| self.cameras.get(camera).ok())
                    .is_some_and(|target| matches!(target, RenderTarget::Window(_)))
        })
    }
}

/// Where the open context menu is.
#[derive(SystemParam)]
struct OpenMenus<'w, 's> {
    menus: Query<'w, 's, &'static ContextMenuRootMarker>,
    discover: Query<'w, 's, Entity, With<DiscoverGalleryBillboard>>,
}

impl OpenMenus<'_, '_> {
    /// The Discover panel in the world, when every open menu is on that.
    fn all_on(&self) -> Option<Entity> {
        let on_discover =
            !self.menus.is_empty() && self.menus.iter().all(|menu| menu.in_discover_world);
        self.discover.single().ok().filter(|_| on_discover)
    }
}

/// Finds where the pointer is and whether the scene can have it, and starts
/// this frame's offers.
fn aim_scene_pointer(
    view: PointerView,
    pause_menu: Option<Res<PauseMenuState>>,
    capture: Option<Res<UiInputCapture>>,
    interface: DrawnInterface,
    open_menus: OpenMenus,
    surfaces: Query<&GlobalTransform>,
    mut pointer: ResMut<ScenePointer>,
    mut offers: ResMut<PointerOffers>,
) {
    let pointer = &mut *pointer;
    pointer.free = Aim::default();
    pointer.owner = PointerOwner::Nobody;
    pointer
        .press
        .take_if(|press| press.phase == PressPhase::Ended);
    offers.cursor = None;
    offers.ray = None;
    offers.offered.clear();
    offers.claim = None;
    offers.held = None;
    offers.menu_on = None;
    let (Ok((window, options)), Ok((camera, drawn_from, pose))) =
        (view.window.single(), view.camera.single())
    else {
        return;
    };
    pointer.view = *pose;
    let size = window.resolution.physical_size();
    let size = view
        .render_resolution
        .as_deref()
        .map_or(size, |resolution| resolution.target_size(size));
    let aim_at = |cursor: Vec2| {
        let render_position = cursor_to_render_target_position(window, cursor, size);
        let through = |pose| camera.viewport_to_world(pose, render_position?).ok();
        Aim {
            cursor: Some(cursor),
            render_position,
            ray: through(drawn_from),
            view_ray: through(&GlobalTransform::IDENTITY).map(|ray| *ray.direction),
        }
    };
    let host_cursor = host_cursor_position(window, options, view.passthrough.as_deref());
    // The crosshair is at the center also on compositors (Wayland) where the
    // window cannot put the cursor there itself.
    let cursor = if view.right_drag.look_dragging() {
        Some(view_center(window))
    } else {
        host_cursor
    };
    pointer.free = cursor.map_or_else(Aim::default, aim_at);
    if let Some(press) = &mut pointer.press {
        let shown_at = |from, point| {
            let viewport = camera.world_to_viewport(from, point).ok()?;
            Some(viewport / size.as_vec2() * window.size())
        };
        if view.right_drag.has_pointer() {
            let looked_from = view.right_drag.began_at();
            let in_view = |direction| shown_at(&GlobalTransform::IDENTITY, direction);
            press.drift(host_cursor, looked_from, &surfaces, in_view);
        } else {
            let on_window = |point| shown_at(drawn_from, point);
            let cursor = if view.right_drag.is_undecided() {
                press.followed()
            } else {
                host_cursor
            };
            let moved = view.right_drag.pointer_motion();
            press.follow(cursor, moved, &surfaces, on_window, aim_at);
        }
    }

    let capture = capture.as_deref();
    if spatial_viewer_ui::pause_menu_captures_input(pause_menu.as_deref(), capture) {
        pointer.take_away();
        return;
    }
    let held = pointer
        .press
        .as_ref()
        .and_then(|press| press.owner.target());
    offers.held = held.map(|hit| hit.target.clone());
    let menu_open = capture.is_some_and(|capture| capture.context_menu_open);
    offers.menu_on = menu_open.then(|| open_menus.all_on()).flatten();
    // The interface finds what is under the pointer from the window's
    // pointer events, which stop while the view lets the pointer through.
    let passed_through = options.is_some_and(|options| !options.hit_test);
    let over_interface = capture
        .is_some_and(|capture| capture.pointer_over_ui || capture.pointer_over_plugin_surface)
        || passed_through
            && cursor.is_some_and(|cursor| interface.is_at(cursor * window.scale_factor()));
    if over_interface || menu_open && offers.menu_on.is_none() {
        pointer.owner = PointerOwner::Interface;
        return;
    }
    if pointer.free.ray.is_none() {
        return;
    }
    pointer.owner = PointerOwner::Space;
    // Whoever holds a press keeps the pointer, so nothing is hit-tested.
    if !pointer.holds() {
        offers.cursor = pointer.free.cursor;
        offers.ray = pointer.free.ray;
    }
}

/// Picks who has the pointer, and tells a press or release.
fn resolve_scene_pointer(
    input: PressInput,
    mut wheel: MessageReader<MouseWheel>,
    mut right_clicks: MessageReader<WorldRightClick>,
    offers: Res<PointerOffers>,
    pause_menu: Option<Res<PauseMenuState>>,
    capture: Option<Res<UiInputCapture>>,
    right_drag: Res<RightDragCursorState>,
    mut pointer: ResMut<ScenePointer>,
) {
    let pointer = &mut *pointer;
    pointer.wheel.clear();
    let notches = wheel.read().map(spatial_viewer_ui::wheel_notches);
    pointer.wheel.extend(notches);
    let right_clicked = right_clicks.read().count() > 0;
    pointer.right_clicked = None;
    pointer.double_clicked = None;
    if spatial_viewer_ui::pause_menu_captures_input(pause_menu.as_deref(), capture.as_deref()) {
        pointer.take_away();
        return;
    }

    let owner_among = |place: &PointerOwner, layers: fn(PointerLayer) -> bool| {
        if *place != PointerOwner::Space {
            return place.clone();
        }
        // A menu is over the gizmos too.
        let layers =
            |layer| layers(layer) && (offers.menu_on.is_none() || layer == PointerLayer::Scene);
        let owner = offers
            .topmost(layers)
            .cloned()
            .map_or(PointerOwner::Space, PointerOwner::Target);
        let on_menu = |panel| {
            owner
                .on(panel)
                .is_some_and(|hit| hit.region == Region::Content)
        };
        if offers.menu_on.is_some_and(|panel| !on_menu(panel)) {
            return PointerOwner::Interface;
        }
        owner
    };
    let place = std::mem::take(&mut pointer.owner);
    let hovered = match &offers.claim {
        Some(claim) => PointerOwner::Target(claim.clone()),
        None => owner_among(&place, |_| true),
    };

    // Between two clicks, either makes them no double-click.
    if !pointer.wheel.is_empty() || right_clicked {
        pointer.last_click = None;
    }
    match &mut pointer.press {
        // It is hidden or gone, and nothing is left to follow the pointer.
        Some(press) if offers.held.is_some() => press.let_go(),
        Some(press) => {
            let travelled = right_drag.pointer_travel();
            press.go_on(&input, travelled, &pointer.wheel, &pointer.view);
            if press.phase == PressPhase::Ended {
                pointer.follow_clicks();
            }
        }
        None => {
            pointer.press = Press::beginning(&input, &hovered, pointer.free, &pointer.view);
            if let Some(press) = &mut pointer.press {
                if let Some(PointerTarget::TranslateGizmo(_)) =
                    hovered.target().map(|hit| &hit.target)
                {
                    press.clicks_on = owner_among(&place, |layer| layer == PointerLayer::Scene);
                }
            }
        }
    }

    if right_clicked {
        pointer.right_clicked = Some(match (&offers.claim, &pointer.press) {
            (Some(claim), _) => PointerOwner::Target(claim.clone()),
            // What is dragged over the interface has no menu there.
            (None, Some(press)) if place != PointerOwner::Interface => press.owner.clone(),
            (None, _) => owner_among(&place, |layer| layer == PointerLayer::Scene),
        });
    }
    (pointer.owner, pointer.aim) = match &pointer.press {
        Some(press) => (press.owner.clone(), press.aim),
        None => (hovered, pointer.free),
    };
}

/// Keeps the viewer at full speed for input that still waits for its frame,
/// and for a held press, which what it holds follows.
fn keep_drawing(mut commands: Commands, pointer: Res<ScenePointer>, frames: Res<InputFrames>) {
    if pointer.holds() || frames.is_waiting() {
        commands.trigger(crate::frame_pacing::Draw);
    }
}

/// Tells the interface to leave what comes with a press on the scene to that,
/// and takes the wheel from it.
fn tell_interface(
    pointer: Res<ScenePointer>,
    capture: Option<ResMut<UiInputCapture>>,
    mut wheel: ResMut<Messages<MouseWheel>>,
) {
    let holds = pointer.press.is_some()
        && matches!(pointer.owner, PointerOwner::Space | PointerOwner::Target(_));
    if let Some(mut capture) = capture {
        capture.scene_holds_pointer = holds;
    }
    // The panel in the world scrolls by it, as one on the window does.
    let on_panel = pointer.target().is_some_and(|hit| {
        matches!(hit.target, PointerTarget::Surface(_)) && hit.region == Region::Content
    });
    if holds && !on_panel {
        wheel.clear();
    }
}
