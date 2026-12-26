//! What the user asked for, and undoing it. Every window, the row and the
//! gallery have a wish: a place, and for a window a size. An undo step holds
//! the wishes before and after of what the user changed. How an application
//! answers a request never enters a step.
//!
//! Captures and entities come and go between commands, so wishes name a
//! window by its OS id and process.
use super::keyboard::LiveWindowKeyboard;
use super::placement::{screen_layout, start_window, StartedWindow};
use super::{
    placement, remove_window, spawn_live_window, window_geometry, FramedSurfaceGeometry,
    LiveScreen, LiveWindow, LiveWindowAssets, Placeable, WindowFrame,
};
use crate::arrangement_history::ArrangementHistory;
use crate::catalog_load::CatalogLoadTask;
use crate::discover_world::DiscoverGalleryBillboard;
use crate::folders::FolderViewState;
use crate::manual_spacing::{PlaceableMoved, SelectionState};
use crate::scene_pointer::{ScenePointer, ScenePointerSystems};
use bevy::prelude::*;
use desktop_windows::{Error, WindowId};
use spatial_viewer_ui::{
    DiscoverInWorld, EditRequest, PauseMenuState, ViewSettings, ViewerNotices,
};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Client(WindowId, u32);

impl StartedWindow {
    pub(super) fn client(&self) -> Client {
        Client(self.id, self.process_id)
    }
}

/// A point that stays put whatever size the window turns out to have: the
/// edge or corner opposite the one last dragged, or after a move the
/// window's origin (`edge` zero).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Stand {
    point: Transform,
    edge: IVec2,
}

impl Stand {
    pub(super) fn here(point: Transform) -> Self {
        Self {
            point,
            edge: IVec2::ZERO,
        }
    }

    fn opposite(edge: IVec2, mut pose: Transform, size: UVec2) -> Self {
        pose.translation = pose.transform_point(window_geometry(size).opposite(edge));
        Self { point: pose, edge }
    }

    pub(super) fn pose(&self, size: UVec2) -> Transform {
        let mut pose = self.point;
        if self.edge != IVec2::ZERO {
            pose.translation = pose.transform_point(-window_geometry(size).opposite(self.edge));
        }
        pose
    }
}

/// Where the row stands: by its center, or by the edge of the window in it
/// that was last resized.
#[derive(Clone, Debug, Default)]
pub(crate) struct RowStand {
    /// As last laid out. It follows from the held edge while there is one.
    pub(super) pose: Transform,
    held: Option<(Client, Stand)>,
}

impl PartialEq for RowStand {
    fn eq(&self, other: &Self) -> bool {
        self.held == other.held && (self.held.is_some() || self.pose == other.pose)
    }
}

impl RowStand {
    pub(super) fn here(pose: Transform) -> Self {
        Self { pose, held: None }
    }
}

/// The windows docked side by side. The row outlasts its screen, so undo can
/// bring an emptied one back.
#[derive(Resource, Default)]
pub(crate) struct LiveRow {
    pub(super) order: Vec<Client>,
    pub(super) stand: RowStand,
    /// Its screen in the world, there while it holds windows.
    pub(super) screen: Option<Entity>,
}

impl LiveRow {
    pub(super) fn remove(&mut self, client: Client) {
        self.order.retain(|&member| member != client);
        self.stand.held.take_if(|(held, _)| *held == client);
    }

    /// Docks a window among its neighbours in `order` that are still here.
    fn insert(&mut self, client: Client, order: &[Client]) {
        let at = order.iter().position(|&member| member == client);
        let (left, right) = order.split_at(at.unwrap_or(order.len()));
        let here = |member: &Client| self.order.iter().position(|other| other == member);
        let slot = left.iter().rev().find_map(here).map(|slot| slot + 1);
        let slot = slot.or_else(|| right.iter().find_map(here));
        // Whoever came since docked at the end.
        self.order.insert(slot.unwrap_or(0), client);
    }

    /// Where the row and its windows are when they have these sizes.
    pub(super) fn poses(
        &self,
        size_of: impl Fn(Client) -> Option<UVec2>,
    ) -> (Transform, Vec<(Client, Transform)>, Vec2) {
        let (members, sizes): (Vec<_>, Vec<_>) = self
            .order
            .iter()
            .filter_map(|&member| Some((member, size_of(member)?)))
            .unzip();
        let geometries: Vec<_> = sizes.iter().map(|&size| window_geometry(size)).collect();
        let layout = screen_layout(&geometries);
        let mut row = self.stand.pose;
        if let Some((held, stand)) = &self.stand.held {
            if let Some(slot) = members.iter().position(|member| member == held) {
                row = stand.pose(sizes[slot]);
                row.translation = row.transform_point(-layout.origins[slot].extend(0.0));
            }
        }
        let place = |origin: &Vec2| Transform {
            translation: row.transform_point(origin.extend(0.0)),
            rotation: row.rotation,
            scale: Vec3::ONE,
        };
        let poses = members
            .into_iter()
            .zip(layout.origins.iter().map(place))
            .collect();
        (row, poses, layout.panel_size)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Place {
    Pinned(Stand),
    /// In the row, which had this order.
    Docked(Vec<Client>),
}

/// What an application was asked for, until it takes a size by itself.
pub(super) struct Asked {
    last: UVec2,
    /// The final request whose answer is still out.
    out: Option<u64>,
    dragging: bool,
}

/// Numbers the final requests, for all windows and their later captures.
static REQUESTS: AtomicU64 = AtomicU64::new(1);

impl LiveWindow {
    pub(super) fn client(&self) -> Client {
        Client(self.id, self.process_id)
    }

    pub(super) fn place(&self, row: &LiveRow) -> Place {
        if row.order.contains(&self.client()) {
            Place::Docked(row.order.clone())
        } else {
            Place::Pinned(self.stand)
        }
    }

    fn shown_size(&self) -> UVec2 {
        self.frame_size
    }

    fn waits(&self) -> bool {
        self.asked.as_ref().is_some_and(|asked| asked.out.is_some())
    }

    /// The size asked for while the answer is out, else the one shown.
    pub(super) fn wished_size(&self) -> UVec2 {
        let asked = self.asked.as_ref().filter(|asked| asked.out.is_some());
        asked.map_or(self.frame_size, |asked| asked.last)
    }

    pub(super) fn ask(&mut self, size: UVec2, dragging: bool) -> Result<(), Error> {
        let request = (!dragging).then(|| REQUESTS.fetch_add(1, Ordering::Relaxed));
        let size = UVec2::from_array(self.capture.request_resize(size.to_array(), request)?);
        let before = self.asked.take();
        let out = before.as_ref().and_then(|asked| asked.out);
        // Other sizes may still come from the way here.
        let passed = before.is_some_and(|asked| asked.dragging && asked.last != size);
        let settled = out.is_none() && !passed && size == self.frame_size;
        self.asked = Some(Asked {
            last: size,
            out: request.filter(|_| !settled).or(out),
            dragging,
        });
        Ok(())
    }

    /// Takes the size of a new frame. The built-in session tells which request
    /// a frame answers. Elsewhere a size that comes no nearer to the one asked
    /// for is the application's own.
    pub(super) fn take_size(&mut self, size: UVec2, answers: Option<u64>) {
        let before = std::mem::replace(&mut self.frame_size, size);
        let Some(asked) = &mut self.asked else {
            return;
        };
        let away = |from: UVec2| from.as_ivec2().distance_squared(asked.last.as_ivec2());
        let nearer = away(size) < away(before);
        match asked.out {
            Some(out) if answers.map_or(size == asked.last, |last| last >= out) => asked.out = None,
            Some(_) if answers.is_some() || nearer => {}
            _ if size != before => self.asked = None,
            _ => {}
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Wish {
    pub(super) place: Place,
    /// Only where the user changed it, or takes the window away.
    pub(super) size: Option<UVec2>,
}

/// One thing the user changed, as they wished it before and after.
pub(crate) enum WindowEdit {
    /// `None` is a window that is not in the world.
    Window {
        client: Client,
        title: String,
        wishes: [Option<Wish>; 2],
    },
    Row {
        stands: [RowStand; 2],
        /// The windows in the same step moved it.
        follows: bool,
    },
    Gallery {
        /// The gallery entity, and the request for Discover it answers.
        shown: (Entity, u32),
        wishes: [(Transform, Option<UVec2>); 2],
    },
}

impl WindowEdit {
    /// What became of a window, and of the row if it was or is in it.
    pub(super) fn window(
        client: Client,
        title: &str,
        wishes: [Option<Wish>; 2],
        stood: &RowStand,
        row: &LiveRow,
    ) -> Vec<Self> {
        let stands = [stood.clone(), row.stand.clone()];
        let docked = |wish: &Wish| matches!(wish.place, Place::Docked(_));
        let in_row = wishes.iter().flatten().any(docked);
        if wishes[0] == wishes[1] && (!in_row || stands[0] == stands[1]) {
            return Vec::new();
        }
        let mut edits = vec![Self::Window {
            client,
            title: title.to_owned(),
            wishes,
        }];
        if in_row {
            edits.push(Self::Row {
                stands,
                follows: true,
            });
        }
        edits
    }
}

/// Everybody's wishes at button-down, and what the press has moved since.
#[derive(Resource, Default)]
pub(super) struct Press {
    windows: Vec<(Client, Place, UVec2, bool)>,
    row: RowStand,
    gallery: Option<(Entity, Transform)>,
    lifted: Vec<Entity>,
}

/// Runs before anything acts on the press.
pub(super) fn note_wishes(
    mut press: ResMut<Press>,
    windows: Query<&LiveWindow>,
    row: Res<LiveRow>,
    gallery: Query<(Entity, &Transform), With<DiscoverGalleryBillboard>>,
) {
    press.windows = windows
        .iter()
        .map(|w| (w.client(), w.place(&row), w.wished_size(), w.waits()))
        .collect();
    press.row = row.stand.clone();
    press.gallery = gallery.single().ok().map(|(entity, pose)| (entity, *pose));
}

/// A pose other than the one last laid out is where the user put it.
fn take_moves(
    mut moves: MessageReader<PlaceableMoved>,
    mut press: ResMut<Press>,
    mut row: ResMut<LiveRow>,
    mut windows: Query<(&mut LiveWindow, &Transform)>,
    screens: Query<&Transform, With<LiveScreen>>,
) {
    press.lifted.extend(moves.read().filter_map(|event| {
        let PlaceableMoved::Lifted(entity) = *event else {
            return None;
        };
        Some(entity)
    }));
    for (mut window, pose) in &mut windows {
        if window.stand.pose(window.frame_size) != *pose {
            window.stand = Stand::here(*pose);
        }
    }
    let screen = row.screen.and_then(|screen| screens.get(screen).ok());
    if let Some(pose) = screen.filter(|&pose| *pose != row.stand.pose) {
        row.stand = RowStand::here(*pose);
    }
}

/// Whatever ends the press ends its moves: a release, or a menu that takes
/// the pointer. A popped-out card is no part of the arrangement.
fn record_moves(
    mut press: ResMut<Press>,
    selection: Res<SelectionState>,
    windows: Query<&LiveWindow>,
    row: Res<LiveRow>,
    gallery: Query<(Entity, &Transform), With<DiscoverGalleryBillboard>>,
    pause: Res<PauseMenuState>,
    mut history: ResMut<ArrangementHistory>,
) {
    let gallery = gallery.single().ok();
    history.row_shown = row.screen.is_some() || !row.order.is_empty();
    history.gallery_shown = gallery.map(|(entity, _)| (entity, pause.discover_requests));
    if selection.pressing() || press.lifted.is_empty() {
        return;
    }
    let lifted = std::mem::take(&mut press.lifted);
    if row.screen.is_some_and(|screen| lifted.contains(&screen)) {
        history.selected(WindowEdit::Row {
            stands: [press.row.clone(), row.stand.clone()],
            follows: false,
        });
    }
    for window in lifted.iter().filter_map(|&entity| windows.get(entity).ok()) {
        let client = window.client();
        let Some((_, before, ..)) = press.windows.iter().find(|(of, ..)| *of == client) else {
            continue;
        };
        let wishes =
            [before.clone(), window.place(&row)].map(|place| Some(Wish { place, size: None }));
        for edit in WindowEdit::window(client, &window.title, wishes, &press.row, &row) {
            history.selected(edit);
        }
    }
    if let Some(((entity, pose), (_, before))) = gallery
        .zip(press.gallery)
        .filter(|((entity, _), (held, _))| entity == held && lifted.contains(entity))
    {
        history.selected(WindowEdit::Gallery {
            shown: (entity, pause.discover_requests),
            wishes: [(before, None), (*pose, None)],
        });
    }
}

fn resize_live_windows(
    mut requests: MessageReader<crate::window_frame::FrameResize>,
    mut windows: Query<(&mut LiveWindow, &mut WindowFrame)>,
    mut row: ResMut<LiveRow>,
    press: Res<Press>,
    mut history: ResMut<ArrangementHistory>,
) {
    for request in requests.read() {
        let Ok((mut window, mut frame)) = windows.get_mut(request.root) else {
            continue;
        };
        frame.resizing = request.dragging;
        if let Err(error) = window.ask(request.size, request.dragging) {
            frame.resizing = false;
            frame.limits = None;
            warn!("cannot resize {:?}: {error}", window.title);
            continue;
        }
        let client = window.client();
        let (size, pose) = request.before;
        let stand = Stand::opposite(request.edge, pose, size);
        let docked = row.order.contains(&client);
        if docked {
            row.stand.held = Some((client, stand));
        } else {
            window.stand = stand;
        }
        let before = press.windows.iter().find(|(of, ..)| *of == client);
        let Some((_, place, size, waited)) = before.filter(|_| !request.dragging) else {
            continue;
        };
        // With no answer out, what was on screen stood by this edge as well.
        // Said that way, undo keeps the edge still until the answer to it.
        let mut wishes = [(place.clone(), *size), (window.place(&row), request.size)];
        let mut stood = press.row.clone();
        let docked = |place: &Place| matches!(place, Place::Docked(_));
        if !docked(place) {
            if !waited {
                wishes[0].0 = wishes[1].0.clone();
            }
        } else if !press
            .windows
            .iter()
            .any(|(_, at, _, waits)| *waits && docked(at))
        {
            stood.held = row.stand.held;
        }
        let wishes = wishes.map(|(place, size)| {
            let size = Some(size);
            Some(Wish { place, size })
        });
        history.window(WindowEdit::window(
            client,
            &window.title,
            wishes,
            &stood,
            &row,
        ));
    }
}

fn reopen(client: Client) -> Result<StartedWindow, Error> {
    let open = desktop_windows::list_windows()?;
    let window = open
        .iter()
        .find(|w| Client(w.id, w.process_id) == client)
        .ok_or(Error::WindowClosed)?;
    start_window(window)
}

/// Carries wishes out. The layout then places the windows by them.
#[derive(bevy::ecs::system::SystemParam)]
struct Wishes<'w, 's> {
    commands: Commands<'w, 's>,
    notices: ResMut<'w, ViewerNotices>,
    assets: Res<'w, LiveWindowAssets>,
    materials: ResMut<'w, Assets<StandardMaterial>>,
    windows: Query<'w, 's, (Entity, &'static mut LiveWindow)>,
    row: ResMut<'w, LiveRow>,
    keyboard: ResMut<'w, LiveWindowKeyboard>,
    settings: ResMut<'w, ViewSettings>,
    in_world: ResMut<'w, DiscoverInWorld>,
    pause: Res<'w, PauseMenuState>,
    gallery: Query<
        'w,
        's,
        (
            Entity,
            &'static mut Transform,
            &'static mut WindowFrame,
            &'static mut Placeable,
        ),
        With<DiscoverGalleryBillboard>,
    >,
}

impl Wishes<'_, '_> {
    /// The row's order, and every pose and size on screen and once all
    /// answers are in.
    fn look(&self) -> (Vec<Client>, Vec<(Transform, Vec2)>) {
        let sizes = [LiveWindow::shown_size, LiveWindow::wished_size];
        let windows = sizes.into_iter().flat_map(|size| {
            let of = |client| self.windows.iter().find(|(_, w)| w.client() == client);
            let (_, docked, _) = self.row.poses(|client| Some(size(of(client)?.1)));
            self.windows.iter().map(move |(_, window)| {
                let size = size(window);
                let slot = docked.iter().find(|(member, _)| *member == window.client());
                let pose = slot.map_or_else(|| window.stand.pose(size), |(_, pose)| *pose);
                (pose, size.as_vec2())
            })
        });
        let discover = self.settings.discover_size.as_vec2();
        let gallery = self.gallery.iter().map(|(_, pose, ..)| *pose);
        let gallery = gallery.chain([Transform::IDENTITY]);
        let poses = windows.chain(gallery.map(|pose| (pose, discover)));
        (self.row.order.clone(), poses.collect())
    }

    /// Whether that changed anything on screen, or will.
    fn carry_out(
        &mut self,
        edits: &[WindowEdit],
        side: usize,
        open: fn(Client) -> Result<StartedWindow, Error>,
    ) -> bool {
        let (order, before) = self.look();
        let mut acted = false;
        // All leave the row first: a slot is told by the neighbours in it.
        for edit in edits {
            if let WindowEdit::Window { client, .. } = edit {
                self.row.remove(*client);
            }
        }
        for edit in edits {
            match edit {
                WindowEdit::Window {
                    client,
                    title,
                    wishes,
                } => {
                    let live = self
                        .windows
                        .iter()
                        .find(|(_, window)| window.client() == *client)
                        .map(|(entity, _)| entity);
                    match (&wishes[side], live) {
                        (Some(wish), Some(entity)) => self.set(entity, wish),
                        (Some(wish), None) if wishes[1 - side].is_none() => match open(*client) {
                            Ok(started) => {
                                acted = true;
                                self.bring_back(started, wish);
                            }
                            Err(error) => self
                                .notices
                                .post(format!("Could not bring back {title}: {error}")),
                        },
                        (None, Some(entity)) => {
                            acted = true;
                            remove_window(
                                entity,
                                *client,
                                &mut self.commands,
                                &mut self.row,
                                &mut self.keyboard,
                            );
                        }
                        _ => {}
                    }
                }
                WindowEdit::Row { stands, .. } => self.row.stand = stands[side].clone(),
                WindowEdit::Gallery { shown, wishes } => self.set_gallery(*shown, wishes[side]),
            }
        }
        let windows = &self.windows;
        let shown = |client| {
            let mut windows = windows.iter().map(|(_, window)| window);
            Some(windows.find(|w| w.client() == client)?.frame_size)
        };
        self.row.stand.pose = self.row.poses(shown).0;
        let (order_after, after) = self.look();
        acted
            || order != order_after
            || before.iter().zip(&after).any(|(before, after)| {
                before.1 != after.1
                    || !before.0.translation.abs_diff_eq(after.0.translation, 1e-4)
                    || !before.0.rotation.abs_diff_eq(after.0.rotation, 1e-4)
            })
    }

    fn set(&mut self, entity: Entity, wish: &Wish) {
        let Ok((_, mut window)) = self.windows.get_mut(entity) else {
            return;
        };
        match &wish.place {
            Place::Pinned(stand) => window.stand = *stand,
            Place::Docked(order) => self.row.insert(window.client(), order),
        }
        let asked = window.asked.as_ref().map(|asked| asked.last);
        let missing = |size: &UVec2| *size != window.wished_size() && Some(*size) != asked;
        if let Some(size) = wish.size.filter(missing) {
            if let Err(error) = window.ask(size, false) {
                warn!("cannot resize {:?}: {error}", window.title);
            }
        }
    }

    fn bring_back(&mut self, started: StartedWindow, wish: &Wish) {
        let stand = match &wish.place {
            Place::Pinned(stand) => *stand,
            Place::Docked(order) => {
                self.row.insert(started.client(), order);
                Stand::here(self.row.stand.pose)
            }
        };
        spawn_live_window(
            &mut self.commands,
            &self.assets,
            &mut self.materials,
            started,
            stand,
            wish.size,
        );
    }

    /// Reopening Discover puts it somewhere new, which undo leaves alone.
    fn set_gallery(&mut self, shown: (Entity, u32), (at, size): (Transform, Option<UVec2>)) {
        if let Some(size) = size {
            self.settings.discover_size = size;
            self.in_world.size = size;
        }
        let Ok((entity, mut pose, mut frame, mut placeable)) = self.gallery.single_mut() else {
            return;
        };
        if let Some(size) = size {
            let pixel = frame.geometry.pixel_world_size;
            frame.geometry = FramedSurfaceGeometry::from_pixel_size(size, pixel);
            *placeable = frame.geometry.placeable();
        }
        if shown == (entity, self.pause.discover_requests) {
            *pose = at;
        }
    }
}

fn restore_window_arrangement(
    mut history: ResMut<ArrangementHistory>,
    task: Res<CatalogLoadTask>,
    mut folders: ResMut<FolderViewState>,
    mut wishes: Wishes,
    #[cfg(test)] fixture: Option<Res<ReopenFixture>>,
) {
    #[cfg(test)]
    let reopen = fixture
        .as_ref()
        .map_or(reopen as fn(_) -> _, |fixture| fixture.0);
    if let Some(direction) = history.request.take() {
        let mut arrangement = task.arrangement();
        let revision = arrangement.revision();
        let back = direction == EditRequest::Undo;
        history.step(&mut arrangement, back, |edits| {
            wishes.carry_out(edits, usize::from(!back), reopen)
        });
        if arrangement.revision() != revision {
            folders.relayout(None);
        }
    }
}

#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct ArrangeWindows;

/// The way from what the user does to where windows are.
pub(super) fn arrange_windows(app: &mut App) {
    app.init_resource::<LiveRow>()
        .init_resource::<Press>()
        .add_systems(
            PreUpdate,
            note_wishes
                .run_if(|pointer: Res<ScenePointer>| pointer.pressed().is_some())
                .in_set(ScenePointerSystems::Deliver),
        )
        .add_systems(
            Update,
            (
                take_moves,
                placement::follow_placeable_moves,
                record_moves.before(crate::folders::record_arrangement_history),
                resize_live_windows,
                restore_window_arrangement
                    .after(crate::arrangement_history::apply_edit_requests)
                    .after(crate::folders::apply_folder_commands),
                super::show_live_window_frames,
                placement::layout_live_row,
            )
                .chain()
                .in_set(ArrangeWindows)
                .after(crate::manual_spacing::handle_selection_and_drag),
        );
}

#[cfg(test)]
#[derive(Resource)]
pub(super) struct ReopenFixture(fn(Client) -> Result<StartedWindow, Error>);

#[cfg(all(test, target_os = "linux"))]
mod random_tests;
#[cfg(all(test, target_os = "linux"))]
mod resize_tests;
