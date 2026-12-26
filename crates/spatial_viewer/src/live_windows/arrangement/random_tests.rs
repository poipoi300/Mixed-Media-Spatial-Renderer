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

    /// Whether the user cannot know yet what became of the last request.
    fn waits(&self) -> bool {
        match self.kind {
            2 if self.last.is_some_and(|last| last != self.size) => true,
            _ => !self.asked.is_empty(),
        }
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

/// The row by its center, or by the point opposite an edge of a window.
type RowSpot = (Transform, Option<(Client, IVec2)>);
type Panel = (Transform, UVec2);

#[derive(Clone, Default)]
struct Change {
    windows: Vec<(Client, [Option<Wanted>; 2])>,
    row: Option<[RowSpot; 2]>,
    /// The user moved the row itself.
    row_moved: bool,
    gallery: Option<[Panel; 2]>,
}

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
                row: (Transform::IDENTITY, None),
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
            let Some(asked) = &window.asked else {
                continue;
            };
            let program = &mut self.programs[kind as usize];
            let number = asked.out.filter(|&out| out > program.heard);
            let passed = asked.dragging && program.last != Some(asked.last);
            if number.is_some() || passed {
                if kind == 2 {
                    // Such a system passes on only the newest request.
                    program.asked.clear();
                }
                program.asked.push_back((asked.last, number));
                program.heard = number.unwrap_or(program.heard);
                program.last = Some(asked.last);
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
        let program = &mut self.programs[kind as usize];
        let Some((asked, number)) = program.asked.pop_front() else {
            return;
        };
        let next = program.draws(asked);
        let on_the_way = (program.size + next) / 2;
        let silent = next != asked && kind == 2;
        program.size = next;
        program.answered = number.unwrap_or(program.answered);
        let answers = (kind != 2).then_some(program.answered);
        self.publish(kind);
        if let Some(window) = shown.filter(|_| !silent) {
            if kind == 2 && self.dice.roll(2) == 0 {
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
                same_place(point, at, &format!("{context}: window {kind} by {edge}"));
            }
        }
        if let (at, Some((client, edge))) = self.model.row {
            let entity = entity(&mut self.app, client).unwrap();
            same_place(
                self.point(entity, edge),
                at,
                &format!("{context}: held in the row"),
            );
        } else if let Some(screen) = self.screen() {
            same_place(
                pose(&self.app, screen),
                self.model.row.0,
                &format!("{context}: the row"),
            );
        }
        let discover = self.app.world().resource::<ViewSettings>().discover_size;
        assert_eq!(discover, self.model.gallery.1, "{context}: Discover's size");
        same_place(pose(&self.app, self.panel), self.model.gallery.0, &context);
    }

    fn point(&self, entity: Entity, edge: IVec2) -> Transform {
        let mut at = pose(&self.app, entity);
        if edge != IVec2::ZERO {
            let geometry = window_geometry(size(&self.app, entity));
            at.translation = at.transform_point(geometry.opposite(edge));
        }
        at
    }

    fn leaves_row(&mut self, client: Client) {
        self.model.order.retain(|&other| other != client);
        if self.model.row.1.is_some_and(|(held, _)| held == client) {
            let screen = self.screen().unwrap();
            self.model.row = (pose(&self.app, screen), None);
        }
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
        let row_before = self.model.row;
        let before: Vec<_> = kinds.iter().map(|&kind| self.spot(kind)).collect();
        for &kind in &kinds {
            self.leaves_row(self.programs[kind as usize].client);
        }
        let shift = |mut at: Transform| {
            at.translation.x += 3.;
            at
        };
        for (&kind, &entity) in kinds.iter().zip(&windows) {
            let at = shift(pose(&self.app, entity));
            self.model.spots.insert(kind, Spot::At(at, IVec2::ZERO));
        }
        if let Some(row) = row {
            self.model.row = (shift(pose(&self.app, row)), None);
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
        end_press(&mut self.app);
        let row_after = self.model.row;
        let mut change = Change {
            row: row.map(|_| [row_before, row_after]),
            row_moved: row.is_some(),
            gallery: with_gallery.then_some([panel_before, self.model.gallery]),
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
            if before == after && row_before == row_after {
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
        let mut to = size(&self.app, window);
        to.x = 30 + self.dice.roll(70) as u32;
        if edge.y != 0 {
            to.y = 20 + self.dice.roll(30) as u32;
        }
        let held_point = self.point(window, edge);
        let docked = self.model.order.contains(&client);
        let mut sizes = [self.wanted_size(kind), to];
        let waits = if docked {
            let mut members = self.model.order.iter();
            members.any(|&member| self.programs[self.kind(member) as usize].waits())
        } else {
            self.programs[kind as usize].waits()
        };
        let (spot, row_before) = (self.spot(kind), self.model.row);
        self.say(format_args!("resize {kind} by {edge} to {to}"));
        let held = grab(&mut self.app, window, edge);
        let mut before = spot.clone();
        if docked {
            self.model.row = (held_point, Some((client, edge)));
        } else {
            self.model.spots.insert(kind, Spot::At(held_point, edge));
            if !waits {
                before = self.spot(kind);
            }
        }
        if self.dice.roll(3) == 0 {
            let halfway = UVec2::new(to.x + 10, to.y);
            drag(&mut self.app, held, halfway, true);
            self.listen();
            self.program_acts();
            if self.programs[kind as usize].closed {
                return;
            }
        }
        drag(&mut self.app, held, to, false);
        let row_after = self.model.row;
        let row_before = if waits { row_before } else { row_after };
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

    fn delete(&mut self) {
        let mut kinds = self.live();
        kinds.retain(|_| self.dice.roll(2) == 0);
        let row_before = self.model.row;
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
        for (client, wanted) in &change.windows {
            self.leaves_row(*client);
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
        // Nobody sees what the window goes through until it is back.
        for &kind in &kinds {
            let program = &mut self.programs[kind as usize];
            let last = program.asked.pop_back();
            program.asked.clear();
            program
                .asked
                .extend(last.filter(|&(last, _)| last != program.size));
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
                let (size, idle) = (program.size, program.asked.is_empty());
                if let Some(window) = shown.filter(|_| kind != 2 || idle) {
                    show(&mut self.app, window, size, answers);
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
        self.leaves_row(client);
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
        let depths = |app: &App| app.world().resource::<ArrangementHistory>().depths();
        let model = [self.model.done.len(), self.model.undone.len()];
        assert_eq!(depths(&self.app), model, "seed {}: steps", self.seed);
        let side = usize::from(!back);
        self.say(format_args!("step, back {back}"));
        if back {
            undo(&mut self.app);
        } else {
            redo(&mut self.app);
        }
        let left = depths(&self.app);
        let taken = model[side] - left[side];
        let kept = left[1 - side] - model[1 - side];
        assert!(kept <= 1 && kept <= taken, "seed {}", self.seed);
        for step in 0..taken {
            let steps = [&mut self.model.done, &mut self.model.undone];
            let change = steps.into_iter().nth(side).unwrap().pop().unwrap();
            self.carry_out(&change, side);
            if step + 1 == taken && kept == 1 {
                let steps = [&mut self.model.done, &mut self.model.undone];
                steps.into_iter().nth(1 - side).unwrap().push(change);
            }
        }
        self.listen();
        taken > 0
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
            if let Some((client, _)) = row[side].1.filter(|(held, _)| !here.contains(held)) {
                // Its window has closed, so the row stands where it stood.
                assert!(self.programs[self.kind(client) as usize].closed);
                self.model.row = (self.app.world().resource::<LiveRow>().stand.pose, None);
            }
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

fn same_place(at: Transform, expected: Transform, context: &str) {
    assert!(
        at.translation.abs_diff_eq(expected.translation, 2e-3)
            && at.rotation.abs_diff_eq(expected.rotation, 1e-3),
        "{context}: {at:?} is not {expected:?}"
    );
}

fn same_look(
    shown: &[Option<(Transform, UVec2)>],
    expected: &[Option<(Transform, UVec2)>],
    context: &str,
) {
    for (shown, expected) in shown.iter().zip(expected) {
        assert_eq!(shown.map(|s| s.1), expected.map(|s| s.1), "{context}");
        if let (Some(shown), Some(expected)) = (shown, expected) {
            same_place(shown.0, expected.0, context);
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
            same_look(&shown, &expected, &format!("seed {seed}, back: {back}"));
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
