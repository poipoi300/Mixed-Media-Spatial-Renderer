use std::path::Path;

use bevy::ecs::schedule::ExecutorKind;
use bevy::input::mouse::{MouseMotion, MouseScrollUnit};
use bevy::window::WindowEvent;

use super::*;
use spatial_viewer_ui::{Action, AnimationSettings, BillboardControls};

use crate::base_atlas::BaseBillboardAtlas;
use crate::folder_labels::{place_folder_handles, FolderHandleKind, FolderHandles, FolderTag};
use crate::folders::{
    animate_folder_shells, sync_folder_shells, update_billboard_hover, DropTargets,
    FolderShellAssets,
};
use crate::image_loading::BillboardPoint;
use crate::image_morph::ImageMorph;
use crate::manual_spacing::{ImagePointIndex, SelectionState, TranslateGizmo};
use crate::test_fixtures::{
    collect_rs_files, mask_comments_and_strings, mouse_button, scroll, set_primary_cursor,
    test_code_ranges,
};
use crate::viewer_plugins::scene_3d::{offer_plugin_primitives, PluginScene3dState};
use crate::{ExplorerScene, BILLBOARD_WORLD_SIZE};

mod click_tests;
mod hold_tests;
mod press_tests;

const NEAR: f32 = 6.0;
const FAR: f32 = 14.0;

/// Everything in the scene the pointer can be on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    LoadedPicture,
    BaseTile,
    MidTile,
    MorphedPicture,
    FolderCube,
    FolderTag,
    FolderClose,
    StripButton,
    PanelContent,
    PanelBar,
    Card,
    CardButton,
    PluginPrimitive,
    GizmoArrow,
    AxisGizmo,
}

impl Kind {
    const ALL: [Self; 15] = [
        Self::LoadedPicture,
        Self::BaseTile,
        Self::MidTile,
        Self::MorphedPicture,
        Self::FolderCube,
        Self::FolderTag,
        Self::FolderClose,
        Self::StripButton,
        Self::PanelContent,
        Self::PanelBar,
        Self::Card,
        Self::CardButton,
        Self::PluginPrimitive,
        Self::GizmoArrow,
        Self::AxisGizmo,
    ];

    /// One test atlas shows one tile, and a morph shows the images instead
    /// of the atlas and the folders.
    fn shows_with(self, other: Self) -> bool {
        use Kind::{BaseTile, FolderClose, FolderCube, FolderTag, MidTile, MorphedPicture};
        let either = |kind: Kind, others: &[Kind]| {
            (self == kind && others.contains(&other)) || (other == kind && others.contains(&self))
        };
        self != other
            && !either(BaseTile, &[MidTile])
            && !either(
                MorphedPicture,
                &[BaseTile, MidTile, FolderCube, FolderTag, FolderClose],
            )
    }

    fn layer(self) -> PointerLayer {
        match self {
            Self::AxisGizmo => PointerLayer::Corner,
            Self::GizmoArrow => PointerLayer::Gizmo,
            _ => PointerLayer::Scene,
        }
    }

    fn scrolls(self) -> bool {
        matches!(self, Self::PanelContent | Self::PluginPrimitive)
    }
}

type Spot = (PointerTarget, Region);

/// A view of a scene with the pointer in it.
struct View {
    app: App,
    cursor: Vec2,
}

impl View {
    const SIZE: UVec2 = UVec2::new(1280, 720);

    /// The pointer is where all of `kinds` can be.
    fn over(kinds: &[Kind]) -> Self {
        let mut app = crate::test_fixtures::scene_app();
        app.add_plugins(ScenePointerPlugin)
            .insert_resource(bevy::time::TimeUpdateStrategy::ManualDuration(
                std::time::Duration::from_millis(16),
            ))
            .init_resource::<PluginScene3dState>()
            .add_systems(
                PreUpdate,
                offer_plugin_primitives.in_set(ScenePointerSystems::Offer),
            )
            .edit_schedule(PreUpdate, |schedule| {
                schedule.set_executor_kind(ExecutorKind::SingleThreaded);
            });
        crate::test_fixtures::camera_at(Transform::IDENTITY)
            .with_perspective(PerspectiveProjection {
                aspect_ratio: 1280.0 / 720.0,
                ..default()
            })
            .with_viewport(Self::SIZE)
            .spawn(app.world_mut());
        let cursor = if kinds.contains(&Kind::AxisGizmo) {
            crate::axis_gizmo::show_for_test(app.world_mut(), Self::SIZE.as_vec2())
        } else {
            Self::SIZE.as_vec2() * 0.5
        };
        crate::test_fixtures::spawn_primary_window(app.world_mut(), Self::SIZE, Some(cursor));
        Self { app, cursor }
    }

    /// Puts a `kind` under the pointer, `distance` away, and tells how it
    /// offers itself.
    fn place(&mut self, kind: Kind, distance: f32) -> Spot {
        let world = self.app.world_mut();
        let ray = {
            let mut cameras =
                world.query_filtered::<(&Camera, &GlobalTransform), With<FlyCamera>>();
            let (camera, pose) = cameras.single(world).unwrap();
            camera.viewport_to_world(pose, self.cursor).unwrap()
        };
        let toward = *ray.direction;
        let at = ray.origin + toward * distance;
        let surface = |world: &mut World, surface: PointerSurface, spot: Vec2, region| {
            let pose = Transform::from_translation(at - spot.extend(0.0));
            let entity = spawn_surface(world, surface, pose);
            (PointerTarget::Surface(entity), region)
        };
        match kind {
            Kind::LoadedPicture => {
                let point = crate::test_fixtures::point(7, at);
                add_to_scene(world, &point);
                let (entity, _) = crate::image_loading::make_test_resident(world, point);
                world
                    .entity_mut(entity)
                    .insert((GlobalTransform::from_translation(at), Visibility::Visible));
                (PointerTarget::Picture(7), Region::Content)
            }
            Kind::BaseTile | Kind::MidTile => {
                add_to_scene(world, &crate::test_fixtures::point(1, at));
                world.insert_resource(BaseBillboardAtlas::showing_picture_at(
                    at,
                    BILLBOARD_WORLD_SIZE,
                    kind == Kind::MidTile,
                ));
                (PointerTarget::Picture(1), Region::Content)
            }
            Kind::MorphedPicture => {
                let points = [crate::test_fixtures::point(1, at)];
                add_to_scene(world, &points[0]);
                world.insert_resource(ImageMorph::displacing(&points, Transform::IDENTITY));
                (PointerTarget::Picture(1), Region::Content)
            }
            Kind::FolderCube => {
                let key = FolderKey::group("cube");
                let center = at + toward * 1.5;
                let mut scene = world.resource_mut::<ExplorerScene>();
                scene.folders.add_closed_cube(key.clone(), center, 3.0);
                (PointerTarget::Folder(key), Region::Content)
            }
            Kind::FolderTag | Kind::FolderClose => {
                let (name, handle, region) = if kind == Kind::FolderTag {
                    ("tag", FolderHandleKind::Label, Region::Handle)
                } else {
                    ("close", FolderHandleKind::Close, Region::Control)
                };
                let key = FolderKey::group(name);
                // Its cube is behind the viewer.
                let behind = ray.origin - toward * 100.0;
                let mut scene = world.resource_mut::<ExplorerScene>();
                scene.folders.add_closed_cube(key.clone(), behind, 3.0);
                world
                    .resource_mut::<FolderHandles>()
                    .place(key.clone(), handle, at, 2.0);
                (PointerTarget::Folder(key), region)
            }
            Kind::StripButton => surface(
                world,
                PointerSurface::quad(Region::Control),
                Vec2::ZERO,
                Region::Control,
            ),
            Kind::PanelContent | Kind::PanelBar => {
                let geometry = crate::discover_world::gallery_geometry(
                    crate::discover_world::DISCOVER_UI_LOGICAL_SIZE,
                    BILLBOARD_WORLD_SIZE,
                );
                let (spot, region) = if kind == Kind::PanelBar {
                    (Vec2::ZERO, Region::Handle)
                } else {
                    (geometry.content_center(), Region::Content)
                };
                surface(world, geometry.pointer_surface(), spot, region)
            }
            Kind::Card | Kind::CardButton => {
                let half = Vec2::splat(BILLBOARD_WORLD_SIZE * 0.5);
                let card = crate::discover_world::card_pointer_surface(half, BILLBOARD_WORLD_SIZE);
                let (spot, region) = if kind == Kind::CardButton {
                    let button = crate::discover_world::card_return_button_center(
                        half,
                        BILLBOARD_WORLD_SIZE,
                    );
                    (button, Region::Control)
                } else {
                    (Vec2::ZERO, Region::Handle)
                };
                surface(world, card, spot, region)
            }
            Kind::PluginPrimitive => {
                let sphere = PluginScene3dState::showing_sphere("p/m", 7, at + toward, 1.0);
                world.insert_resource(sphere);
                let target = PointerTarget::PluginPrimitive {
                    module_key: "p/m".to_owned(),
                    prim_id: 7,
                };
                (target, Region::Content)
            }
            Kind::GizmoArrow => {
                let root = world.spawn_empty().id();
                world
                    .resource_mut::<TranslateGizmo>()
                    .set_for_test(root, at - Vec3::X * 1.2, 2.0);
                world
                    .resource_mut::<SelectionState>()
                    .select_only([], [], [root]);
                (PointerTarget::TranslateGizmo(0), Region::Handle)
            }
            Kind::AxisGizmo => (PointerTarget::AxisGizmo, Region::Control),
        }
    }

    /// Something new, right before the camera.
    fn cover(&mut self) -> Spot {
        let pose = Transform::from_xyz(0.0, 0.0, -1.0).with_scale(Vec3::splat(9.0));
        let surface = PointerSurface::quad(Region::Content);
        let entity = spawn_surface(self.app.world_mut(), surface, pose);
        (PointerTarget::Surface(entity), Region::Content)
    }

    fn frame(&mut self) -> &ScenePointer {
        self.app.update();
        let world = self.app.world_mut();
        world.resource_mut::<ButtonInput<MouseButton>>().clear();
        world.resource::<ScenePointer>()
    }

    /// A frame, and whether it told the interface that the scene holds the
    /// pointer.
    fn told_the_interface(&mut self) -> bool {
        self.frame();
        let capture = self.app.world().resource::<UiInputCapture>();
        capture.scene_holds_pointer
    }

    fn button(&mut self, action: Action, down: bool) {
        let button = mouse_button(&self.app, action);
        let mut buttons = self
            .app
            .world_mut()
            .resource_mut::<ButtonInput<MouseButton>>();
        if down {
            buttons.press(button);
        } else {
            buttons.release(button);
        }
    }

    fn point_at(&mut self, cursor: Vec2) {
        self.cursor = cursor;
        set_primary_cursor(self.app.world_mut(), Some(cursor));
    }

    /// Turns the view to the right.
    fn turn(&mut self, radians: f32) {
        let world = self.app.world_mut();
        let mut cameras =
            world.query_filtered::<(&mut Transform, &mut GlobalTransform), With<FlyCamera>>();
        let (mut pose, mut drawn_from) = cameras.single_mut(world).unwrap();
        pose.rotate_y(-radians);
        *drawn_from = (*pose).into();
    }

    fn move_mouse(&mut self, pixels: f32) {
        self.app
            .world_mut()
            .write_message(WindowEvent::from(MouseMotion {
                delta: Vec2::new(pixels, 0.0),
            }));
    }

    fn right_click(&mut self) -> Option<PointerOwner> {
        self.button(Action::Look, true);
        assert_eq!(self.frame().right_clicked(), None, "only a release clicks");
        self.button(Action::Look, false);
        let clicked = self.frame().right_clicked().cloned();
        assert_eq!(self.frame().right_clicked(), None, "it clicks once");
        clicked
    }

    fn capture(&mut self, edit: impl FnOnce(&mut UiInputCapture)) {
        edit(&mut self.app.world_mut().resource_mut::<UiInputCapture>());
    }
}

fn add_to_scene(world: &mut World, point: &BillboardPoint) {
    let mut scene = world.resource_mut::<ExplorerScene>();
    scene.image_points.push(point.clone());
    let index = ImagePointIndex::new(&scene.image_points);
    world.insert_resource(index);
}

fn spawn_surface(world: &mut World, surface: PointerSurface, pose: Transform) -> Entity {
    world
        .spawn((
            surface,
            pose,
            GlobalTransform::from(pose),
            InheritedVisibility::VISIBLE,
        ))
        .id()
}

fn spot(owner: &PointerOwner) -> Option<Spot> {
    owner.target().map(|hit| (hit.target.clone(), hit.region))
}

#[test]
fn the_topmost_of_any_two_things_has_the_pointer() {
    let mut pairs = 0;
    for front in Kind::ALL {
        for back in Kind::ALL {
            if !front.shows_with(back) {
                continue;
            }
            pairs += 1;
            let context = format!("{front:?} in front of {back:?}");
            let mut view = View::over(&[front, back]);
            let near = (front, view.place(front, NEAR));
            let far = (back, view.place(back, FAR));
            // What is drawn over the scene is on top at any distance.
            let ((kind, on_top), (kind_under, under)) = if front.layer() <= back.layer() {
                (near, far)
            } else {
                (far, near)
            };

            // Hover, with the wheel.
            scroll(view.app.world_mut(), 1.0);
            let pointer = view.frame();
            assert_eq!(spot(pointer.owner()).as_ref(), Some(&on_top), "{context}");
            assert_eq!(pointer.wheel(), 1.0, "{context}");
            assert_eq!(pointer.free_wheel().is_empty(), kind.scrolls(), "{context}");

            // A right-click, which goes through the gizmos.
            let clicked = [(kind, &on_top), (kind_under, &under)]
                .into_iter()
                .find(|(kind, _)| kind.layer() == PointerLayer::Scene)
                .map(|(_, spot)| spot);
            let owner = view.right_click().expect("a right-click has an owner");
            assert_eq!(spot(&owner).as_ref(), clicked, "{context}");

            // A press, held while something else comes between, and released
            // over that.
            view.button(Action::Select, true);
            let pointer = view.frame();
            assert_eq!(pointer.pressed().and_then(spot).as_ref(), Some(&on_top));
            let cover = view.cover();
            view.move_mouse(DRAG_MOTION_THRESHOLD);
            scroll(view.app.world_mut(), 1.0);
            assert!(view.told_the_interface(), "{context}");
            let pointer = view.app.world().resource::<ScenePointer>();
            assert!(pointer.holds() && pointer.drags(), "{context}");
            assert_eq!(pointer.pressed(), None, "{context}: it is pressed once");
            assert_eq!(spot(pointer.owner()).as_ref(), Some(&on_top), "{context}");
            assert_eq!(pointer.free_wheel().is_empty(), kind.scrolls(), "{context}");
            let owner = view.right_click().expect("a right-click has an owner");
            assert_eq!(spot(&owner).as_ref(), Some(&on_top), "{context}: held");
            view.button(Action::Select, false);
            let pointer = view.frame();
            assert!(pointer.ended() && !pointer.holds(), "{context}");
            assert!(!pointer.clicked(), "{context}: a drag is no click");
            assert_eq!(spot(pointer.owner()).as_ref(), Some(&on_top), "{context}");

            assert!(!view.told_the_interface(), "{context}");
            let pointer = view.app.world().resource::<ScenePointer>();
            assert!(!pointer.ended(), "{context}");
            let next = if kind.layer() == PointerLayer::Scene {
                &cover
            } else {
                &on_top
            };
            assert_eq!(spot(pointer.owner()).as_ref(), Some(next), "{context}");
        }
    }
    assert_eq!(pairs, 15 * 14 - 2 * 6);
}

#[test]
fn the_interface_is_over_everything_in_the_scene() {
    let sources: [fn(&mut UiInputCapture, bool); 3] = [
        |capture, on| capture.pointer_over_ui = on,
        |capture, on| capture.pointer_over_plugin_surface = on,
        |capture, on| capture.context_menu_open = on,
    ];
    for kind in Kind::ALL {
        for interface in sources {
            let mut view = View::over(&[kind]);
            let under = view.place(kind, NEAR);
            view.capture(|capture| interface(capture, true));
            scroll(view.app.world_mut(), 1.0);
            let pointer = view.frame();
            assert_eq!(*pointer.owner(), PointerOwner::Interface, "{kind:?}");
            assert!(pointer.free_wheel().is_empty(), "{kind:?}");
            assert_eq!(view.right_click(), Some(PointerOwner::Interface));

            // A press on it stays its own, wherever the pointer goes.
            view.button(Action::Select, true);
            let pointer = view.frame();
            assert_eq!(pointer.pressed(), Some(&PointerOwner::Interface));
            view.capture(|capture| interface(capture, false));
            assert!(!view.told_the_interface(), "{kind:?}: it is its own press");
            let pointer = view.app.world().resource::<ScenePointer>();
            assert_eq!(*pointer.owner(), PointerOwner::Interface, "{kind:?}");
            view.button(Action::Select, false);
            assert_eq!(*view.frame().owner(), PointerOwner::Interface, "{kind:?}");
            assert_eq!(spot(view.frame().owner()), Some(under.clone()));

            // So does one on the thing under it.
            view.button(Action::Select, true);
            view.frame();
            view.capture(|capture| interface(capture, true));
            assert_eq!(spot(view.frame().owner()), Some(under.clone()));
            let capture = view.app.world().resource::<UiInputCapture>();
            if kind == Kind::PluginPrimitive && capture.context_menu_open {
                // An open menu hides what plugins draw, held or not.
                let pointer = view.app.world().resource::<ScenePointer>();
                assert!(pointer.ended() && !pointer.clicked());
                continue;
            }
            assert_eq!(view.right_click(), Some(PointerOwner::Interface));
            view.button(Action::Select, false);
            assert_eq!(spot(view.frame().owner()), Some(under));
            assert_eq!(*view.frame().owner(), PointerOwner::Interface, "{kind:?}");
        }
    }
}

#[test]
fn the_interface_is_found_where_the_window_draws_it() {
    use bevy::ecs::system::RunSystemOnce;

    let mut app = crate::test_fixtures::scene_app();
    app.add_plugins(bevy::input::InputPlugin);
    crate::test_fixtures::add_interface_layout(&mut app);
    let size = UVec2::new(800, 600);
    crate::test_fixtures::spawn_primary_window(app.world_mut(), size, None);
    let elsewhere = RenderTarget::Image(Handle::<Image>::default().into());
    for (target, left) in [(RenderTarget::default(), 100.0), (elsewhere, 400.0)] {
        let camera = crate::test_fixtures::spawn_interface_camera(app.world_mut(), target, size);
        app.world_mut().spawn((
            Button,
            Node {
                position_type: PositionType::Absolute,
                left: Val::Px(left),
                top: Val::Px(50.0),
                width: Val::Px(200.0),
                height: Val::Px(80.0),
                ..default()
            },
            bevy::ui::UiTargetCamera(camera),
        ));
    }
    crate::test_fixtures::advance_frames(&mut app, 3);
    for (point, found) in [
        (Vec2::new(110.0, 60.0), true),
        (Vec2::new(290.0, 120.0), true),
        (Vec2::new(200.0, 140.0), false),
        (Vec2::ZERO, false),
        // The other one is not in the window.
        (Vec2::new(500.0, 90.0), false),
    ] {
        let is_at = move |interface: DrawnInterface| interface.is_at(point);
        let at = app.world_mut().run_system_once(is_at).unwrap();
        assert_eq!(at, found, "{point}");
    }
}

#[test]
fn nothing_has_the_pointer_under_a_fullscreen_modal() {
    let mut view = View::over(&[Kind::Card]);
    let card = view.place(Kind::Card, NEAR);
    view.button(Action::Select, true);
    assert_eq!(spot(view.frame().owner()), Some(card.clone()));
    // It takes over the press held, too.
    view.capture(|capture| capture.menu_open = true);
    scroll(view.app.world_mut(), 1.0);
    let pointer = view.frame();
    assert_eq!(*pointer.owner(), PointerOwner::Nobody);
    assert!(pointer.ended() && !pointer.clicked());
    assert_eq!(pointer.wheel(), 0.0);
    assert!(!view.frame().ended(), "it ends once");
    view.capture(|capture| capture.menu_open = false);
    let pointer = view.frame();
    assert!(!pointer.holds(), "a press begun before the modal is over");
    assert_eq!(spot(pointer.owner()), Some(card));
}

#[test]
fn the_pointer_is_still_told_where_it_is_under_a_fullscreen_modal() {
    let mut view = View::over(&[Kind::Card]);
    view.place(Kind::Card, NEAR);
    let held_at = view.cursor;
    view.button(Action::Select, true);
    view.frame();
    view.capture(|capture| capture.menu_open = true);
    view.point_at(held_at + Vec2::X * 40.0);
    // What was held stays where it was let go.
    let pointer = view.frame();
    assert!(pointer.ended());
    assert_eq!(pointer.cursor(), Some(held_at));
    for step in 2..4 {
        let at = held_at + Vec2::X * 40.0 * step as f32;
        view.point_at(at);
        let pointer = view.frame();
        assert_eq!(pointer.cursor(), Some(at));
        assert_eq!(spot(pointer.owner()), None);
    }
}

#[test]
fn right_drag_looks_around_over_anything_also_while_it_is_held() {
    for kind in Kind::ALL {
        for held in [false, true] {
            let context = format!("{kind:?}, held: {held}");
            let mut view = View::over(&[kind]);
            let under = view.place(kind, NEAR);
            if held {
                view.button(Action::Select, true);
                view.frame();
            }
            view.button(Action::Look, true);
            view.frame();
            view.move_mouse(30.0);
            view.frame();
            let look = view.app.world().resource::<RightDragCursorState>();
            assert!(look.look_dragging(), "{context}");
            assert_eq!(look.look_delta(), Vec2::new(30.0, 0.0), "{context}");
            if held {
                assert_eq!(spot(view.frame().owner()), Some(under), "{context}");
            }
            view.button(Action::Look, false);
            assert_eq!(view.frame().right_clicked(), None, "{context}: it looked");
        }
    }
}

#[test]
fn of_things_that_touch_the_smaller_has_the_pointer() {
    let mut view = View::over(&[]);
    for kind in [Kind::LoadedPicture, Kind::FolderTag, Kind::StripButton] {
        let placed = view.place(kind, NEAR);
        assert_eq!(spot(view.frame().owner()), Some(placed));
    }
}

#[test]
fn a_folder_s_cube_covers_what_is_behind_it_also_before_its_tag() {
    let mut view = View::over(&[]);
    let cube = view.place(Kind::FolderCube, NEAR);
    let PointerTarget::Folder(key) = &cube.0 else {
        unreachable!("a cube is a folder's");
    };
    let tag_at = Vec3::NEG_Z * FAR;
    let mut handles = view.app.world_mut().resource_mut::<FolderHandles>();
    handles.place(key.clone(), FolderHandleKind::Label, tag_at, 2.0);
    view.place(Kind::Card, NEAR + 1.0);
    assert_eq!(spot(view.frame().owner()), Some(cube));
}

#[test]
fn a_resting_pointer_stays_on_a_folder_or_off_it_as_the_folder_grows() {
    let mut view = View::over(&[]);
    let (folder, _) = view.place(Kind::FolderCube, NEAR);
    let PointerTarget::Folder(key) = &folder else {
        unreachable!("a cube is a folder's");
    };
    let world = view.app.world_mut();
    // As Bevy's own plugin for it does.
    world.register_required_components::<Mesh3d, Visibility>();
    world.spawn(FolderTag::for_test(key.clone(), Vec2::new(1.2, 0.5)));
    let mut meshes = world.remove_resource::<Assets<Mesh>>().unwrap();
    let mut walls = Assets::default();
    let assets = FolderShellAssets::new(&mut meshes, &mut walls, BILLBOARD_WORLD_SIZE);
    view.app
        .insert_resource(assets)
        .insert_resource(AnimationSettings::new(true, 1.0, []))
        .insert_resource(BillboardControls {
            grow_on_hover: true,
            ..BillboardControls::new(1, 0)
        })
        .init_resource::<DropTargets>()
        .add_systems(
            Update,
            (
                update_billboard_hover,
                sync_folder_shells,
                animate_folder_shells,
                place_folder_handles,
            )
                .chain(),
        );
    let on_folder = |view: &mut View| {
        view.frame()
            .target()
            .is_some_and(|hit| hit.target == folder)
    };
    // Down across the cube's lower edge and its tag, and along the tag.
    let middle = View::SIZE.as_vec2() * 0.5;
    let down = (0..36).map(|step| middle + Vec2::new(-120.0, 190.0 + 4.0 * step as f32));
    let along = (0..60).map(|step| middle + Vec2::new(4.0 * step as f32 - 250.0, 260.0));
    let mut spots = [0, 0];
    for at in down.chain(along) {
        view.point_at(Vec2::ZERO);
        for _ in 0..3 {
            view.frame();
        }
        view.point_at(at);
        let first = on_folder(&mut view);
        spots[usize::from(first)] += 1;
        for frame in 1..6 {
            let now = on_folder(&mut view);
            assert_eq!(now, first, "in frame {frame} at {}", at - middle);
        }
    }
    assert!(spots.iter().all(|spots| *spots > 5), "{spots:?}");
}

#[test]
fn of_things_at_the_same_distance_the_same_one_is_always_on_top() {
    let mut world = World::new();
    let mut surfaces: [Entity; 2] = std::array::from_fn(|_| world.spawn_empty().id());
    surfaces.sort();
    let primitive = |prim_id| PointerTarget::PluginPrimitive {
        module_key: "p/m".to_owned(),
        prim_id,
    };
    // Topmost first.
    let targets = [
        PointerTarget::Surface(surfaces[0]),
        PointerTarget::Surface(surfaces[1]),
        PointerTarget::Folder(FolderKey::group("a")),
        PointerTarget::Folder(FolderKey::group("b")),
        PointerTarget::Picture(1),
        PointerTarget::Picture(2),
        primitive(1),
        primitive(2),
    ];
    for (rank, above) in targets.iter().enumerate() {
        for below in &targets[rank + 1..] {
            for order in [[above, below], [below, above]] {
                let mut offers = PointerOffers::default();
                for target in order {
                    let hit = PointerHit {
                        target: target.clone(),
                        region: Region::Content,
                        distance: NEAR,
                        point: Vec3::ZERO,
                        local: Vec2::ZERO,
                    };
                    offers.offer(PointerLayer::Scene, hit);
                }
                let on_top = offers.topmost(|_| true).map(|hit| &hit.target);
                assert_eq!(on_top, Some(above), "offered as {order:?}");
            }
        }
    }
}

#[test]
fn of_a_surface_s_regions_the_first_is_on_top() {
    let corner = Region::Edge(IVec2::new(1, -1));
    let half =
        |x: f32, y: f32| RegionShape::Rect(Rect::from_center_size(Vec2::ZERO, Vec2::new(x, y)));
    let surface = PointerSurface::default()
        .with(
            Region::Control,
            RegionShape::Disc {
                center: Vec2::ZERO,
                radius: 1.0,
            },
        )
        .with(Region::Content, half(4.0, 4.0))
        .with(corner, half(6.0, 6.0));
    for (at, region) in [
        (Vec2::ZERO, Some(Region::Control)),
        (Vec2::splat(0.9), Some(Region::Content)),
        (Vec2::new(2.9, -2.9), Some(corner)),
        (Vec2::new(3.1, 0.0), None),
    ] {
        assert_eq!(surface.region_at(at), region, "{at}");
    }
}

#[test]
fn a_claim_has_the_pointer_whatever_is_under_it() {
    for kind in Kind::ALL {
        let mut view = View::over(&[kind]);
        view.place(kind, NEAR);
        view.capture(|capture| capture.pointer_over_ui = true);
        let holder = view.app.world_mut().spawn_empty().id();
        let claim = move |mut offers: ResMut<PointerOffers>| {
            offers.claim(PointerHit {
                target: PointerTarget::Surface(holder),
                region: Region::Content,
                distance: 0.0,
                point: Vec3::ZERO,
                local: Vec2::ZERO,
            });
        };
        view.app
            .add_systems(PreUpdate, claim.in_set(ScenePointerSystems::Offer));
        assert!(view.frame().on(holder).is_some(), "{kind:?}");
        assert!(view.right_click().unwrap().on(holder).is_some(), "{kind:?}");
    }
}

#[test]
fn a_click_is_quick_and_motionless() {
    for (frames, pixels, clicked) in [
        (1, 0.0, true),
        (1, 3.0, true),
        (1, 4.0, false),
        // A flick, let go of in the frame of its motion.
        (0, 40.0, false),
        (30, 0.0, false),
    ] {
        let mut view = View::over(&[]);
        view.place(Kind::LoadedPicture, NEAR);
        view.button(Action::Select, true);
        view.frame();
        view.move_mouse(pixels);
        for _ in 0..frames {
            assert!(!view.frame().clicked());
        }
        view.button(Action::Select, false);
        let pointer = view.frame();
        assert_eq!(pointer.clicked(), clicked, "{frames} frames, {pixels} px");
        assert!(!view.frame().clicked());
    }
}

#[test]
fn a_held_surface_gives_the_place_on_its_plane_past_its_edges() {
    let mut view = View::over(&[]);
    let (PointerTarget::Surface(card), _) = view.place(Kind::Card, NEAR) else {
        unreachable!("a card is a surface");
    };
    view.button(Action::Select, true);
    let local = view.frame().on(card).unwrap().local;
    assert!(local.length() < 1e-3, "{local}");
    set_primary_cursor(view.app.world_mut(), Some(Vec2::new(1270.0, 360.0)));
    let local = view.frame().on(card).unwrap().local;
    assert!(local.x > BILLBOARD_WORLD_SIZE * 0.6, "{local}");
}

#[test]
fn a_trackpad_s_pixels_add_up_to_notches() {
    let mut view = View::over(&[]);
    for (unit, y, notches) in [
        (MouseScrollUnit::Line, 2.0, 2.0),
        (MouseScrollUnit::Pixel, 56.0, 2.0),
        (MouseScrollUnit::Pixel, -7.0, -0.25),
    ] {
        view.app
            .world_mut()
            .write_message(WindowEvent::from(MouseWheel {
                unit,
                x: 0.0,
                y,
                window: Entity::PLACEHOLDER,
            }));
        let pointer = view.frame();
        assert_eq!(pointer.wheel(), notches, "{y} in {unit:?}");
        assert_eq!(pointer.free_wheel(), [notches]);
    }
}

/// Reads of the pointer that are for the resolver alone.
const RAW_POINTER_INPUT: [&str; 15] = [
    "MouseWheel",
    "AccumulatedMouseScroll",
    "MouseButtonInput",
    "ButtonInput<MouseButton>",
    "MouseButton::Left",
    "just_pressed(Action::Select)",
    "pressed(Action::Select)",
    "just_released(Action::Select)",
    "primary_just_pressed",
    "primary_pressed",
    "cursor_position()",
    "viewport_to_world",
    "viewport_to_ndc",
    "MessageReader<WorldRightClick>",
    "MessageWriter<KeyboardInput>",
];

/// Who may read it still, and what for.
const RAW_POINTER_INPUT_ALLOWED: [(&str, &[&str], &str); 5] = [
    (
        "src/live_windows/input.rs",
        &[
            "MouseWheel",
            "MouseButtonInput",
            "ButtonInput<MouseButton>",
            "MouseButton::Left",
            "cursor_position()",
        ],
        "hands the physical pointer on to applications, under `ScenePointer`'s aim",
    ),
    (
        "src/axis_gizmo.rs",
        &["viewport_to_world"],
        "through the gizmo's own camera, once the gizmo has the pointer",
    ),
    (
        "src/video_strip_layout.rs",
        &["viewport_to_world"],
        "places strips on the view, wherever the pointer is",
    ),
    (
        "src/components.rs",
        &["ButtonInput<MouseButton>"],
        "any button held means the user is busy",
    ),
    (
        "src/state_log.rs",
        &["ButtonInput<MouseButton>"],
        "reports which buttons are down, and acts on nothing",
    ),
];

/// What the interface reads, and makes up, in its input module alone.
const RAW_BUTTON_INPUT: [&str; 4] = [
    "ButtonInput<MouseButton>",
    "MouseButtonInput",
    "MouseButton::",
    "MessageWriter<KeyboardInput>",
];

/// The `needles` in the shipped code of `source`, with their lines.
fn raw_input(
    file: &str,
    source: &str,
    needles: &'static [&'static str],
) -> Vec<(usize, &'static str)> {
    let mut code = mask_comments_and_strings(source).into_bytes();
    let masked = String::from_utf8(code.clone()).unwrap();
    for range in test_code_ranges(file, &masked) {
        for byte in &mut code[range] {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
    }
    let code = String::from_utf8(code).unwrap();
    code.lines()
        .enumerate()
        .flat_map(|(line, text)| {
            needles
                .iter()
                .filter(move |needle| text.contains(**needle))
                .map(move |needle| (line + 1, *needle))
        })
        .collect()
}

/// The source files of the crate at `root`, by their paths in it.
fn sources(root: &Path) -> Vec<(String, String)> {
    let mut files = Vec::new();
    collect_rs_files(&root.join("src"), &mut files);
    files.sort();
    let read = |path: std::path::PathBuf| {
        let file = path.strip_prefix(root).unwrap().to_string_lossy();
        let source = std::fs::read_to_string(&path).unwrap();
        (file.replace('\\', "/"), source)
    };
    files.into_iter().map(read).collect()
}

#[test]
fn only_the_resolver_reads_the_raw_pointer() {
    let mut stray = Vec::new();
    let mut unused: Vec<(&str, &str)> = RAW_POINTER_INPUT_ALLOWED
        .iter()
        .flat_map(|(file, needles, _)| needles.iter().map(|needle| (*file, *needle)))
        .collect();
    for (file, source) in sources(Path::new(env!("CARGO_MANIFEST_DIR"))) {
        if file.starts_with("src/scene_pointer/") || file == "src/test_fixtures.rs" {
            continue;
        }
        for (line, needle) in raw_input(&file, &source, &RAW_POINTER_INPUT) {
            let allowed = RAW_POINTER_INPUT_ALLOWED
                .iter()
                .any(|(of, needles, _)| *of == file && needles.contains(&needle));
            if allowed {
                unused.retain(|allowance| *allowance != (file.as_str(), needle));
            } else {
                stray.push(format!("  {file}:{line} reads `{needle}`"));
            }
        }
    }
    assert!(
        stray.is_empty(),
        "read `crate::scene_pointer::ScenePointer` instead, which has decided who has the \
         pointer (see that module):\n{}",
        stray.join("\n")
    );
    assert!(unused.is_empty(), "no longer needed: {unused:?}");
}

#[test]
fn the_interface_reads_the_buttons_in_one_place() {
    let interface = Path::new(env!("CARGO_MANIFEST_DIR")).join("../spatial_viewer_ui");
    let stray: Vec<String> = sources(&interface)
        .into_iter()
        .filter(|(file, _)| !file.starts_with("src/input_bindings"))
        .flat_map(|(file, source)| {
            let found = raw_input(&file, &source, &RAW_BUTTON_INPUT);
            let tell = move |(line, needle)| format!("  {file}:{line} has `{needle}`");
            found.into_iter().map(tell)
        })
        .collect();
    assert!(
        stray.is_empty(),
        "read `UiPointerInput` or `DiscoverUiPointer` instead, and send made-up input as \
         `WindowEvent`s:\n{}",
        stray.join("\n")
    );
}

#[test]
fn the_raw_pointer_scan_sees_shipped_code_only() {
    let source = r#"
fn shipped(input: ControlInput) -> bool {
    // MouseWheel
    let _ = "MouseWheel";
    input
        .just_pressed(Action::Select)
}
#[cfg(test)]
mod tests {
    fn helper(wheel: MouseWheel) {}
}
"#;
    let found = raw_input("src/example.rs", source, &RAW_POINTER_INPUT);
    let needles: Vec<&str> = found.iter().map(|(_, needle)| *needle).collect();
    assert_eq!(
        needles,
        ["just_pressed(Action::Select)", "pressed(Action::Select)"]
    );
    assert_eq!(found[0].0, 6);
}
