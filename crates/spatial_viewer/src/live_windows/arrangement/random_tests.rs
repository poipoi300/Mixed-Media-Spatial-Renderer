//! Random gestures against applications that answer late, round, refuse or
//! say nothing, compared with a model that only knows what the user asked.
use super::resize_tests::*;
use super::*;
use crate::window_frame::{FrameResize, FRAME_PIXEL};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

const START: UVec2 = UVec2::new(50, 30);
const WINDOWS: u32 = 3;

/// The windows the reopening fixture finds, for all seeds at once.
static OPEN: Mutex<Vec<(Client, UVec2)>> = Mutex::new(Vec::new());

struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % sides as u64) as usize
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> Option<T> {
        (!from.is_empty()).then(|| from[self.roll(from.len())])
    }
}

/// An application: 0 answers at once, 1 later and in steps of ten, 2 only
/// shows frames. In some worlds all refuse some sizes, the last without a word.
struct Program {
    client: Client,
    kind: u32,
    refuses: bool,
    size: UVec2,
    /// Requests it has not got to. Sizes a drag only passed have no number.
    asked: VecDeque<(UVec2, Option<u64>)>,
    heard: u64,
    answered: u64,
    /// The last request, unless the program changed its size after it.
    last: Option<UVec2>,
    closed: bool,
}

impl Program {
    fn draws(&self, asked: UVec2) -> UVec2 {
        let grid = if self.kind == 1 { 10 } else { 1 };
        let drawn = UVec2::new(asked.x / grid * grid, asked.y);
        if self.refuses && drawn.x % 7 == 3 {
            self.size
        } else {
            drawn
        }
    }

    /// Whether the last request may still be answered. Without a word from
    /// the program, a refusal looks like that for ever.
    fn waits(&self) -> bool {
        !self.asked.is_empty() || self.kind == 2 && self.last.is_some_and(|last| last != self.size)
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Spot {
    /// This point of the window stays: its origin, or opposite an edge.
    At(Transform, IVec2),
    Row(Vec<Client>),
}

#[derive(Clone, Debug, PartialEq)]
struct Wanted {
    spot: Spot,
    size: Option<UVec2>,
}

/// The row by the point opposite an edge of a window in it, or by its center.
#[derive(Clone, Copy, Debug)]
struct RowSpot {
    /// Where it last was on screen, for when there is no such window.
    center: Transform,
    held: Option<(Client, IVec2, Transform)>,
}

impl PartialEq for RowSpot {
    fn eq(&self, other: &Self) -> bool {
        self.held == other.held && (self.held.is_some() || self.center == other.center)
    }
}

type Panel = (Transform, UVec2);

#[derive(Clone, Debug, Default)]
struct Change {
    windows: Vec<(Client, [Option<Wanted>; 2])>,
    row: Option<[RowSpot; 2]>,
    /// The user moved the row itself.
    row_moved: bool,
    gallery: Option<[Panel; 2]>,
}

/// The row's order, then every pose and size as shown and as wished.
type Look = (Vec<Client>, Vec<(Transform, UVec2)>);

struct Model {
    spots: HashMap<u32, Spot>,
    order: Vec<Client>,
    row: RowSpot,
    gallery: Panel,
    done: Vec<Change>,
    undone: Vec<Change>,
}

struct World {
    app: App,
    dice: Dice,
    seed: u64,
    panel: Entity,
    programs: Vec<Program>,
    model: Model,
    /// No program does anything by itself, so ends can be compared exactly.
    quiet: bool,
}

impl World {
    fn new(seed: u64) -> Self {
        let mut app = crate::test_fixtures::scene_app();
        // The schedule is tiny; threads only slow it down.
        app.edit_schedule(Update, |schedule| {
            schedule.set_executor_kind(bevy::ecs::schedule::ExecutorKind::SingleThreaded);
        });
        scene(&mut app, |client| {
            let open = OPEN.lock().unwrap();
            let found = open.iter().find(|(other, _)| *other == client);
            found
                .map(|&(_, size)| started(client, size))
                .ok_or(Error::WindowClosed)
        });
        let mut dice = Dice((seed + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let quiet = dice.roll(2) == 0;
        let refuses = dice.roll(2) == 0;
        let mut spots = HashMap::new();
        let programs: Vec<_> = (0..WINDOWS)
            .map(|kind| {
                let client = Client(WindowId::for_tests(kind), seed as u32 + 1);
                let at = Transform::from_xyz(kind as f32 * 5., 0., -4.)
                    .with_rotation(Quat::from_rotation_y(kind as f32 * 0.3));
                open(&mut app, client, START, at);
                spots.insert(kind, Spot::At(at, IVec2::ZERO));
                OPEN.lock().unwrap().push((client, START));
                Program {
                    client,
                    kind,
                    refuses,
                    size: START,
                    asked: VecDeque::new(),
                    heard: 0,
                    answered: 0,
                    last: None,
                    closed: false,
                }
            })
            .collect();
        let at = Transform::from_xyz(0., 9., 0.);
        let panel = gallery(&mut app, at);
        let size = app.world().resource::<ViewSettings>().discover_size;
        let docked = dice.roll(4) as u32;
        let order: Vec<_> = programs
            .iter()
            .map(|p| p.client)
            .take(docked as usize)
            .collect();
        app.world_mut().resource_mut::<LiveRow>().order = order.clone();
        for kind in 0..docked {
            spots.insert(kind, Spot::Row(order.clone()));
        }
        app.update();
        app.update();
        Self {
            app,
            dice,
            seed,
            panel,
            programs,
            quiet,
            model: Model {
                spots,
                order,
                row: RowSpot {
                    center: Transform::IDENTITY,
                    held: None,
                },
                gallery: (at, size),
                done: Vec::new(),
                undone: Vec::new(),
            },
        }
    }

    fn entity(&mut self, kind: u32) -> Option<Entity> {
        let client = self.programs[kind as usize].client;
        entity(&mut self.app, client)
    }

    fn kind(&self, client: Client) -> u32 {
        let program = self.programs.iter().find(|p| p.client == client);
        program.unwrap().kind
    }

    fn live(&mut self) -> Vec<u32> {
        (0..WINDOWS)
            .filter(|&kind| self.entity(kind).is_some())
            .collect()
    }

    fn screen(&self) -> Option<Entity> {
        self.app.world().resource::<LiveRow>().screen
    }

    /// The request that is out, or what is on screen.
    fn wanted_size(&mut self, kind: u32) -> UVec2 {
        let entity = self.entity(kind).unwrap();
        let program = &self.programs[kind as usize];
        let waits = program.waits();
        let last = program.last;
        last.filter(|_| waits)
            .unwrap_or_else(|| size(&self.app, entity))
    }

    fn spot(&self, kind: u32) -> Spot {
        if self
            .model
            .order
            .contains(&self.programs[kind as usize].client)
        {
            Spot::Row(self.model.order.clone())
        } else {
            self.model.spots[&kind].clone()
        }
    }

    /// Hears new requests, as the programs would.
    fn listen(&mut self) {
        for kind in self.live() {
            let entity = self.entity(kind).unwrap();
            let window = self.app.world().get::<LiveWindow>(entity).unwrap();
            let Asked { sizes, request } = &window.asked;
            let Some(&asked) = sizes.last() else {
                continue;
            };
            let program = &mut self.programs[kind as usize];
            let number = request.filter(|&request| request > program.heard);
            let passed = request.is_none() && program.last != Some(asked);
            if number.is_some() || passed {
                program.asked.push_back((asked, number));
                program.heard = number.unwrap_or(program.heard);
                program.last = Some(asked);
            }
        }
        if self.programs[0].asked.is_empty() {
            return self.check();
        }
        self.answer(0);
    }

    /// The program gets to its next request.
    fn answer(&mut self, kind: u32) {
        let shown = self.entity(kind);
        let skips = kind == 2 && self.dice.roll(3) == 0;
        let program = &mut self.programs[kind as usize];
        if skips {
            // Such a system may pass on only the newest request.
            program.asked.drain(..program.asked.len().saturating_sub(1));
        }
        let Some((asked, number)) = program.asked.pop_front() else {
            return;
        };
        let next = program.draws(asked);
        let on_the_way = (program.size + next) / 2;
        let silent = next != asked && kind == 2;
        // Nobody can tell such a frame from the answer to a later request.
        let ambiguous = program.asked.iter().any(|(later, _)| *later == on_the_way);
        program.size = next;
        program.answered = number.unwrap_or(program.answered);
        let answers = (kind != 2).then_some(program.answered);
        self.publish(kind);
        if let Some(window) = shown.filter(|_| !silent) {
            if kind == 2 && !ambiguous && self.dice.roll(2) == 0 {
                show(&mut self.app, window, on_the_way, None);
                self.check();
            }
            show(&mut self.app, window, next, answers);
        }
        self.listen();
    }

    fn publish(&self, kind: u32) {
        let program = &self.programs[kind as usize];
        let mut open = OPEN.lock().unwrap();
        open.retain(|(client, _)| *client != program.client);
        if !program.closed {
            open.push((program.client, program.size));
        }
    }

    /// What happens to one seed, when only that is played.
    fn say(&self, what: std::fmt::Arguments) {
        if std::env::var_os("ARRANGEMENT_SEED").is_some() {
            let row = self.app.world().resource::<LiveRow>();
            eprintln!(
                "{what}\n  row {:?}, {:?}\n  model {:?}",
                row.order, row.stand, self.model.row
            );
        }
    }

    /// What the user holds still never moves, whoever has answered.
    fn check(&mut self) {
        self.say(format_args!("check"));
        let context = format!("seed {}", self.seed);
        let order = self.app.world().resource::<LiveRow>().order.clone();
        assert_eq!(order, self.model.order, "{context}: the row's order");
        for kind in self.live() {
            let entity = self.entity(kind).unwrap();
            if let Spot::At(at, edge) = self.spot(kind) {
                let point = self.point(entity, edge);
                assert_place(point, at, &format!("{context}: window {kind} by {edge}"));
            }
        }
        if let Some((client, edge, at)) = self.model.row.held {
            let entity = entity(&mut self.app, client).unwrap();
            assert_place(
                self.point(entity, edge),
                at,
                &format!("{context}: held in the row"),
            );
        } else if let Some(screen) = self.screen() {
            assert_place(
                pose(&self.app, screen),
                self.model.row.center,
                &format!("{context}: the row"),
            );
        }
        let discover = self.app.world().resource::<ViewSettings>().discover_size;
        assert_eq!(discover, self.model.gallery.1, "{context}: Discover's size");
        assert_place(pose(&self.app, self.panel), self.model.gallery.0, &context);
    }

    fn point(&self, entity: Entity, edge: IVec2) -> Transform {
        let mut at = pose(&self.app, entity);
        if edge != IVec2::ZERO {
            let geometry = window_geometry(size(&self.app, entity));
            at.translation = at.transform_point(geometry.opposite(edge));
        }
        at
    }

    /// Where the row's center and all windows are at these sizes. The layout
    /// itself has its own tests.
    fn laid_out(
        &self,
        spot: RowSpot,
        size_of: &dyn Fn(u32) -> UVec2,
    ) -> (Transform, HashMap<u32, Transform>) {
        let members: Vec<_> = self.model.order.iter().map(|&c| self.kind(c)).collect();
        let geometries: Vec<_> = members
            .iter()
            .map(|&k| window_geometry(size_of(k)))
            .collect();
        let origins = screen_layout(&geometries).origins;
        let mut center = spot.center;
        if let Some((held, edge, at)) = spot.held {
            let slot = members.iter().position(|&kind| kind == self.kind(held));
            let slot = slot.expect("the held window is in the row");
            let from_center = geometries[slot].opposite(edge) + origins[slot].extend(0.);
            center = at;
            center.translation = at.transform_point(-from_center);
        }
        let slots = members.into_iter().zip(origins).map(|(kind, origin)| {
            let mut pose = center;
            pose.translation = center.transform_point(origin.extend(0.));
            (kind, pose)
        });
        let slots = slots.collect();
        (center, slots)
    }

    /// Where a window that stands alone has its origin at this size.
    fn origin(&self, at: Transform, edge: IVec2, size: UVec2) -> Transform {
        let mut origin = at;
        if edge != IVec2::ZERO {
            origin.translation = at.transform_point(-window_geometry(size).opposite(edge));
        }
        origin
    }

    /// The row's spot, with its center as it is on screen.
    fn row_spot(&mut self) -> RowSpot {
        let shown = self.sizes(false);
        let mut spot = self.model.row;
        spot.center = self.laid_out(spot, &|kind| shown[&kind]).0;
        spot
    }

    fn sizes(&mut self, wished: bool) -> HashMap<u32, UVec2> {
        let live = self.live();
        let size_of = |kind| match wished {
            true => self.wanted_size(kind),
            false => {
                let entity = self.entity(kind).unwrap();
                size(&self.app, entity)
            }
        };
        live.iter()
            .copied()
            .zip(live.iter().copied().map(size_of))
            .collect()
    }

    /// What the user sees, and will see once every wish came true.
    fn look(&self, live: &[u32], sizes: &[HashMap<u32, UVec2>; 2]) -> Look {
        let mut seen = vec![self.model.gallery];
        for sizes in sizes {
            // A window that is not back yet has no place in the row.
            let size_of = |kind: u32| sizes.get(&kind).copied().unwrap_or(START);
            let (_, slots) = self.laid_out(self.model.row, &size_of);
            for &kind in live {
                let pose = match self.spot(kind) {
                    Spot::At(at, edge) => self.origin(at, edge, size_of(kind)),
                    Spot::Row(_) => slots[&kind],
                };
                seen.push((pose, size_of(kind)));
            }
        }
        (self.model.order.clone(), seen)
    }

    fn leave_row(&mut self, clients: &[Client]) {
        if self
            .model
            .row
            .held
            .is_some_and(|(held, ..)| clients.contains(&held))
        {
            self.model.row = RowSpot {
                held: None,
                ..self.row_spot()
            };
        }
        self.model.order.retain(|other| !clients.contains(other));
    }

    fn does(&mut self, change: Change) {
        self.model.done.push(change);
        self.model.undone.clear();
    }

    /// Drags some things together; a lone window may be dropped in the row.
    fn drag(&mut self) {
        let mut kinds = self.live();
        kinds.retain(|_| self.dice.roll(2) == 0);
        let with_row = self.dice.roll(4) == 0;
        let row = self.screen().filter(|_| with_row);
        let with_gallery = self.dice.roll(5) == 0;
        let windows: Vec<_> = kinds
            .iter()
            .map(|&kind| self.entity(kind).unwrap())
            .collect();
        let mut held = windows.clone();
        held.extend(row);
        held.extend(with_gallery.then_some(self.panel));
        if held.is_empty() {
            return;
        }
        if self.dice.roll(2) == 0 {
            held.reverse();
        }
        let row_before = self.row_spot();
        let start: Vec<_> = held.iter().map(|&entity| pose(&self.app, entity)).collect();
        let before: Vec<_> = kinds.iter().map(|&kind| self.spot(kind)).collect();
        let clients: Vec<_> = kinds
            .iter()
            .map(|&kind| self.programs[kind as usize].client)
            .collect();
        self.leave_row(&clients);
        let shift = |mut at: Transform| {
            at.translation.x += 3.;
            at
        };
        for (&kind, &entity) in kinds.iter().zip(&windows) {
            let at = shift(pose(&self.app, entity));
            self.model.spots.insert(kind, Spot::At(at, IVec2::ZERO));
        }
        if let Some(row) = row {
            self.model.row = RowSpot {
                center: shift(pose(&self.app, row)),
                held: None,
            };
        }
        let panel_before = self.model.gallery;
        if with_gallery {
            self.model.gallery.0 = shift(self.model.gallery.0);
        }
        self.say(format_args!("drag {kinds:?}, row {with_row}"));
        lift(&mut self.app, &held);
        self.listen();
        for _ in 0..self.dice.roll(3) {
            self.program_acts();
        }
        let returns = self.dice.roll(3) == 0;
        if returns {
            self.say(format_args!("and back"));
            for (&entity, start) in held.iter().zip(start) {
                if let Some(mut pose) = self.app.world_mut().get_mut::<Transform>(entity) {
                    *pose = start;
                }
                if let Some(at) = windows.iter().position(|&window| window == entity) {
                    let spot = Spot::At(start, IVec2::ZERO);
                    self.model.spots.insert(kinds[at], spot);
                } else if Some(entity) == row {
                    self.model.row.center = start;
                } else {
                    self.model.gallery.0 = start;
                }
            }
        }
        self.model.row = self.row_spot();
        if let ([kind], Some(_), true) = (&kinds[..], self.screen(), self.dice.roll(2) == 0) {
            let client = self.programs[*kind as usize].client;
            if self.entity(*kind).is_some() {
                let slot = self.dice.roll(self.model.order.len() + 1);
                self.model.order.insert(slot, client);
                self.app
                    .world_mut()
                    .resource_mut::<LiveRow>()
                    .order
                    .insert(slot, client);
            }
        }
        // Whatever is back where it was still stands as it did.
        let shown = self.sizes(false);
        for (&kind, before) in kinds.iter().zip(&before) {
            let (Spot::At(old, edge), Some(&size)) = (before, shown.get(&kind)) else {
                continue;
            };
            let Spot::At(now, _) = self.model.spots[&kind] else {
                continue;
            };
            if same_place(&self.origin(*old, *edge, size), &now) {
                self.model.spots.insert(kind, before.clone());
            }
        }
        let here = |(client, ..): (Client, IVec2, Transform)| self.model.order.contains(&client);
        if self.model.row != row_before && row_before.held.is_none_or(here) {
            let center = |spot| self.laid_out(spot, &|kind| shown[&kind]).0;
            if same_place(&center(row_before), &center(self.model.row)) {
                self.model.row = row_before;
            }
        }
        let row_after = self.model.row;
        end_press(&mut self.app);
        let row_moved = row.is_some() && row_before != row_after;
        let mut change = Change {
            row: row_moved.then_some([row_before, row_after]),
            row_moved,
            gallery: (with_gallery && !same_place(&panel_before.0, &self.model.gallery.0))
                .then_some([panel_before, self.model.gallery]),
            ..default()
        };
        for (&kind, before) in kinds.iter().zip(before) {
            if self.programs[kind as usize].closed {
                continue;
            }
            let after = self.spot(kind);
            let docked = [&before, &after]
                .iter()
                .any(|spot| matches!(spot, Spot::Row(_)));
            if before == after && (!docked || row_before == row_after) {
                continue;
            }
            if docked {
                change.row = Some([row_before, row_after]);
            }
            let wanted = [before, after].map(|spot| Some(Wanted { spot, size: None }));
            change
                .windows
                .push((self.programs[kind as usize].client, wanted));
        }
        if change.row.is_some() || change.gallery.is_some() || !change.windows.is_empty() {
            self.does(change);
        }
        self.listen();
    }

    fn resize(&mut self) {
        let live = self.live();
        let Some(kind) = self.dice.pick(&live) else {
            return;
        };
        let window = self.entity(kind).unwrap();
        let client = self.programs[kind as usize].client;
        let edges = [IVec2::X, IVec2::NEG_X, IVec2::ONE, IVec2::NEG_Y];
        let edge = self.dice.pick(&edges).unwrap();
        let shown = size(&self.app, window);
        let mut to = shown;
        to.x = self.any_width(shown);
        if edge.y != 0 {
            to.y = 20 + self.dice.roll(30) as u32;
        }
        let held_point = self.point(window, edge);
        let docked = self.model.order.contains(&client);
        let mut sizes = [self.wanted_size(kind), to];
        let [now, wished] = [false, true].map(|wished| self.sizes(wished));
        // With only wished sizes on screen, what the user holds now is where
        // it was wished to be, too.
        let waits = if docked {
            let mut members = self.model.order.iter().map(|&member| self.kind(member));
            members.any(|member| now[&member] != wished[&member])
        } else {
            now[&kind] != wished[&kind]
        };
        let (spot, row_before) = (self.spot(kind), self.row_spot());
        self.say(format_args!("resize {kind} by {edge} to {to}"));
        let held = grab(&mut self.app, window, edge);
        let mut before = spot.clone();
        if docked {
            self.model.row.held = Some((client, edge, held_point));
        } else {
            self.model.spots.insert(kind, Spot::At(held_point, edge));
            if !waits {
                before = self.spot(kind);
            }
        }
        for _ in 0..self.dice.roll(4) {
            let passed = UVec2::new(self.any_width(shown), to.y);
            self.say(format_args!("past {passed}"));
            drag(&mut self.app, held, passed, true);
            self.listen();
            for _ in 0..self.dice.roll(3) {
                self.program_acts();
            }
            if self.programs[kind as usize].closed {
                return;
            }
        }
        let row_after = self.row_spot();
        drag(&mut self.app, held, to, false);
        let row_before = RowSpot {
            held: if waits {
                row_before.held
            } else {
                row_after.held
            },
            ..row_before
        };
        let after = self.spot(kind);
        if sizes[0] != sizes[1] || before != after || docked && row_before != row_after {
            let mut wanted = [before, after].into_iter().map(|spot| {
                let size = Some(std::mem::replace(&mut sizes[0], to));
                Some(Wanted { spot, size })
            });
            let wanted = [wanted.next().unwrap(), wanted.next().unwrap()];
            self.does(Change {
                windows: vec![(client, wanted)],
                row: docked.then_some([row_before, row_after]),
                ..default()
            });
        }
        self.listen();
    }

    /// Often one of a few, so that drags and undos come back to a size.
    fn any_width(&mut self, shown: UVec2) -> u32 {
        match self.dice.roll(6) {
            0 => shown.x,
            1..4 => 30 + 10 * self.dice.roll(7) as u32,
            _ => 30 + self.dice.roll(70) as u32,
        }
    }

    fn delete(&mut self) {
        let mut kinds = self.live();
        kinds.retain(|_| self.dice.roll(2) == 0);
        let row_before = self.row_spot();
        self.model.row = row_before;
        let mut change = Change::default();
        for &kind in &kinds {
            let client = self.programs[kind as usize].client;
            let size = Some(self.wanted_size(kind));
            let spot = self.spot(kind);
            change
                .windows
                .push((client, [Some(Wanted { spot, size }), None]));
        }
        let windows: Vec<_> = kinds
            .iter()
            .map(|&kind| self.entity(kind).unwrap())
            .collect();
        if windows.is_empty() {
            return;
        }
        let clients: Vec<_> = change.windows.iter().map(|(client, _)| *client).collect();
        self.leave_row(&clients);
        for (_, wanted) in &change.windows {
            if let Some(Wanted {
                spot: Spot::Row(_), ..
            }) = wanted[0]
            {
                change.row = Some([row_before; 2]);
            }
        }
        if let Some(row) = &mut change.row {
            row[1] = self.model.row;
        }
        self.say(format_args!("delete {kinds:?}"));
        delete(&mut self.app, windows);
        // The row closes up in the next frame, before anyone can act on it.
        self.app.update();
        if kinds.contains(&2) {
            // Without numbers a window that comes back knows nothing of the
            // requests before, so they are answered by then.
            while !self.programs[2].asked.is_empty() {
                self.answer(2);
            }
        }
        self.does(change);
        self.listen();
    }

    fn resize_gallery(&mut self) {
        let before = self.model.gallery;
        let size = UVec2::new(1200 + self.dice.roll(900) as u32, before.1.y);
        if size == before.1 {
            return;
        }
        let geometry = |size| FramedSurfaceGeometry::from_pixel_size(size, FRAME_PIXEL);
        let pose = geometry(before.1).resized_pose(&geometry(size), IVec2::NEG_X, before.0);
        press(&mut self.app);
        let held = FrameResize {
            before: (before.1, before.0),
            root: self.panel,
            edge: IVec2::NEG_X,
            size,
            dragging: false,
        };
        drag(&mut self.app, held, size, false);
        self.model.gallery = (pose, size);
        self.does(Change {
            gallery: Some([before, (pose, size)]),
            ..default()
        });
        self.listen();
    }

    /// Something an application does, which is never a step.
    fn program_acts(&mut self) {
        let kind = self.dice.roll(WINDOWS as usize) as u32;
        let shown = self.entity(kind);
        match self.dice.roll(if self.quiet { 8 } else { 12 }) {
            0..6 => self.answer(kind),
            6..8 => {
                let program = &self.programs[kind as usize];
                let answers = (kind != 2).then_some(program.answered);
                if let Some(window) = shown {
                    show(&mut self.app, window, program.size, answers);
                }
            }
            8..11 => {
                let program = &mut self.programs[kind as usize];
                if program.closed || program.waits() {
                    return;
                }
                program.size.x = 200 + self.dice.roll(50) as u32;
                program.last = None;
                let (size, answered) = (program.size, program.answered);
                self.publish(kind);
                if let Some(window) = shown {
                    show(&mut self.app, window, size, (kind != 2).then_some(answered));
                }
                self.listen();
            }
            _ => self.close(kind),
        }
    }

    fn close(&mut self, kind: u32) {
        self.say(format_args!("close {kind}"));
        let shown = self.entity(kind);
        let program = &mut self.programs[kind as usize];
        program.closed = true;
        program.asked.clear();
        let client = program.client;
        self.publish(kind);
        let Some(window) = shown else {
            return;
        };
        self.leave_row(&[client]);
        super::resize_tests::close(&mut self.app, window);
        for steps in [&mut self.model.done, &mut self.model.undone] {
            for change in steps.iter_mut() {
                change.windows.retain(|(other, _)| *other != client);
                if change.windows.is_empty() && !change.row_moved {
                    change.row = None;
                }
            }
            steps.retain(|c| !c.windows.is_empty() || c.row.is_some() || c.gallery.is_some());
        }
        self.listen();
    }

    fn step(&mut self, back: bool) -> bool {
        self.compare_depths("before a step");
        let side = usize::from(!back);
        self.say(format_args!("step, back {back}"));
        let live = self.live();
        let mut acted = false;
        while !acted {
            let steps = [&mut self.model.done, &mut self.model.undone];
            let Some(change) = steps.into_iter().nth(side).unwrap().pop() else {
                break;
            };
            let shown = self.sizes(false);
            let mut wished = self.sizes(true);
            let before = self.look(&live, &[shown.clone(), wished.clone()]);
            for (client, wanted) in &change.windows {
                let kind = self.kind(*client);
                let there = live.contains(&kind);
                match (&wanted[side], &wanted[1 - side]) {
                    (None, _) => acted |= there,
                    (_, None) if !there => acted |= !self.programs[kind as usize].closed,
                    (Some(Wanted { size, .. }), _) if there => {
                        wished
                            .entry(kind)
                            .and_modify(|old| *old = size.unwrap_or(*old));
                    }
                    _ => {}
                }
            }
            self.carry_out(&change, side);
            acted = acted || !same_look(&before, &self.look(&live, &[shown, wished]));
            self.say(format_args!("acted {acted}: {change:?}"));
            if acted {
                let steps = [&mut self.model.done, &mut self.model.undone];
                steps.into_iter().nth(1 - side).unwrap().push(change);
            }
        }
        if back {
            undo(&mut self.app);
        } else {
            redo(&mut self.app);
        }
        self.compare_depths("after a step");
        self.listen();
        acted
    }

    fn compare_depths(&self, when: &str) {
        let depths = self.app.world().resource::<ArrangementHistory>().depths();
        let model = [self.model.done.len(), self.model.undone.len()];
        assert_eq!(depths, model, "seed {}: steps {when}", self.seed);
    }

    fn carry_out(&mut self, change: &Change, side: usize) {
        let was = self.model.order.clone();
        let named = |client: &Client| change.windows.iter().any(|(other, _)| other == client);
        self.model.order.retain(|client| !named(client));
        let mut wanted_order = None;
        for (client, wanted) in &change.windows {
            let kind = self.kind(*client);
            let closed = self.programs[kind as usize].closed;
            match &wanted[side] {
                Some(Wanted { spot, .. }) if !closed => match spot {
                    Spot::At(..) => {
                        self.model.spots.insert(kind, spot.clone());
                    }
                    Spot::Row(order) => {
                        self.model.order.push(*client);
                        wanted_order = Some(order.clone());
                    }
                },
                _ => {}
            }
        }
        // Nobody else docks or leaves between two steps, except by closing.
        let here = std::mem::take(&mut self.model.order);
        let mut order = wanted_order.unwrap_or(was);
        order.retain(|client| here.contains(client));
        self.model.order = order;
        if let Some(row) = change.row {
            self.model.row = row[side];
            // If its window has closed, the row stands where it stood.
            let held = &mut self.model.row.held;
            held.take_if(|(held, ..)| !here.contains(held));
        }
        if let Some(gallery) = change.gallery {
            self.model.gallery = gallery[side];
        }
    }

    /// Everything on screen once every answer has arrived.
    fn settle(&mut self) -> Vec<Option<(Transform, UVec2)>> {
        while let Some(kind) = (0..WINDOWS).find(|&k| !self.programs[k as usize].asked.is_empty()) {
            self.answer(kind);
        }
        self.app.update();
        self.check();
        self.compare_depths("at rest");
        (0..WINDOWS)
            .map(|kind| {
                let entity = self.entity(kind)?;
                let size = size(&self.app, entity);
                assert_eq!(
                    size, self.programs[kind as usize].size,
                    "seed {}",
                    self.seed
                );
                Some((pose(&self.app, entity), size))
            })
            .collect()
    }

    /// The sizes are the wished ones as each application draws them.
    fn check_wishes(&mut self) {
        for kind in self.live() {
            let client = self.programs[kind as usize].client;
            let steps = self.model.done.iter().rev();
            let mut wishes = steps
                .flat_map(|change| &change.windows)
                .filter(|(other, _)| *other == client)
                .filter_map(|(_, wanted)| wanted[1].as_ref()?.size);
            if let Some(wish) = wishes.next().filter(|_| self.quiet) {
                let program = &self.programs[kind as usize];
                assert_eq!(program.size, program.draws(wish), "seed {}", self.seed);
            }
        }
    }
}

fn assert_place(at: Transform, expected: Transform, context: &str) {
    assert!(
        at.translation.abs_diff_eq(expected.translation, 2e-3)
            && at.rotation.abs_diff_eq(expected.rotation, 1e-3),
        "{context}: {at:?} is not {expected:?}"
    );
}

fn same_look((order, seen): &Look, (new_order, new): &Look) -> bool {
    let same =
        |(a, b): (&(Transform, UVec2), &(Transform, UVec2))| a.1 == b.1 && same_place(&a.0, &b.0);
    order == new_order && seen.iter().zip(new).all(same)
}

fn assert_look(
    shown: &[Option<(Transform, UVec2)>],
    expected: &[Option<(Transform, UVec2)>],
    context: &str,
) {
    for (shown, expected) in shown.iter().zip(expected) {
        assert_eq!(shown.map(|s| s.1), expected.map(|s| s.1), "{context}");
        if let (Some(shown), Some(expected)) = (shown, expected) {
            assert_place(shown.0, expected.0, context);
        }
    }
}

fn run(seed: u64) {
    let mut world = World::new(seed);
    let start = world.settle();
    for _ in 0..24 {
        match world.dice.roll(16) {
            0..3 => world.drag(),
            3..7 => world.resize(),
            7 => world.delete(),
            8 => world.resize_gallery(),
            9..11 => {
                world.step(true);
            }
            11..13 => {
                world.step(false);
            }
            _ => world.program_acts(),
        }
    }
    while world.step(false) {}
    let end = world.settle();
    world.check_wishes();
    for (back, expected) in [(true, start), (false, end)] {
        while world.step(back) {
            if world.dice.roll(3) == 0 {
                world.program_acts();
            }
        }
        let shown = world.settle();
        // A program that took a size on the way and refused the last one, or
        // heard only that, ends elsewhere when asked for the last one again.
        if world.quiet && (back || !world.programs[0].refuses) {
            assert_look(&shown, &expected, &format!("seed {seed}, back: {back}"));
        }
    }
}

fn run_all(seeds: std::ops::Range<u64>) {
    let failed: Vec<u64> = seeds
        .filter(|&seed| std::panic::catch_unwind(|| run(seed)).is_err())
        .collect();
    assert!(failed.is_empty(), "these seeds fail: {failed:?}");
}

#[test]
fn any_mix_of_gestures_undos_and_answers_keeps_to_the_wishes() {
    let number = |name| std::env::var(name).ok().map(|n| n.parse::<u64>().unwrap());
    if let Some(seed) = number("ARRANGEMENT_SEED") {
        return run(seed);
    }
    let count = number("ARRANGEMENT_SEEDS").unwrap_or(300);
    let share = count / 4;
    std::thread::scope(|scope| {
        for part in 0..4 {
            scope.spawn(move || run_all(part * share..(part + 1) * share));
        }
    });
}
