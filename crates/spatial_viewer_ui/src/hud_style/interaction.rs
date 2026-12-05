//! Pointer, focus and keyboard plumbing shared by HUD widgets.
//!
//! Bevy's UI focus pass sets [`Interaction`] from each node's rounded box.
//! HUD specs give their node a box that holds the whole visible surface
//! (see [`CornerShape::border_radius`](super::CornerShape::border_radius)),
//! and [`trim_hud_hits`] then clears hits that miss the drawn silhouette, such
//! as a press inside a cut corner. It runs before the viewer samples
//! [`UiInputCapture`](crate::UiInputCapture), so such a press neither
//! triggers the widget nor is kept from the 3D scene.
//!
//! Widgets keep lasting state in their own components (a key's `selected`,
//! a cap's `engaged`, a slider's value). [`HudInteraction`] carries only the
//! momentary state: hover, a press in progress, keyboard focus, and whether
//! [`HudDisabled`] switches the widget off.
//!
//! HUD widgets pass the pointer through to the node beneath, so the panel a
//! widget sits on still reports the pointer as over the UI wherever the
//! widget's own shape misses.

use bevy::input::keyboard::{Key, KeyboardInput};
use bevy::input::mouse::{MouseScrollUnit, MouseWheel};
use bevy::input::ButtonState;
use bevy::prelude::*;
use bevy::ui::{FocusPolicy, UiGlobalTransform};
use bevy::window::PrimaryWindow;
use spatial_theme::Theme;

use super::color::ui_color;
use super::dot_matrix::{DotMatrix, MatrixFill, MatrixHead};
use super::theme::HudTheme;

/// Momentary pointer and keyboard state of a HUD widget, written by the HUD
/// input systems every frame.
#[derive(Component, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[require(Interaction, FocusPolicy::Pass)]
pub struct HudInteraction {
    /// The pointer is over the widget's shape.
    pub hovered: bool,
    /// A press that began on the widget is held. It stays held while the
    /// pointer is dragged off the widget, until the button is released.
    pub pressed: bool,
    /// The widget has keyboard focus.
    pub focused: bool,
    /// The widget carries [`HudDisabled`]; every other flag is then false.
    pub disabled: bool,
}

impl HudInteraction {
    /// Hovered, pressed or focused: the widget should look awake.
    pub fn engaged(&self) -> bool {
        self.hovered || self.pressed || self.focused
    }
}

/// Switches a widget off: it shows its disabled look and ignores the pointer
/// and keyboard. Its node still covers the 3D scene.
#[derive(Component, Debug, Clone, Copy, Default)]
pub struct HudDisabled;

/// A widget that takes keyboard focus when pressed. It owns the node's
/// [`Outline`], which draws the theme's focus ring while it has focus.
#[derive(Component, Debug, Clone, Copy, Default)]
#[require(HudInteraction, Outline)]
pub struct HudFocusable;

/// The HUD widget with keyboard focus, if any. A press on a focusable
/// widget focuses it; a press anywhere else, or Escape, clears it.
#[derive(Resource, Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct HudFocus(Option<Entity>);

impl HudFocus {
    /// The focused widget.
    pub fn get(&self) -> Option<Entity> {
        self.0
    }

    /// Focus `entity`, or nothing.
    pub fn set(&mut self, entity: Option<Entity>) {
        self.0 = entity;
    }
}

/// A widget was activated: a press released over it, or Enter or Space
/// while it had focus.
#[derive(Message, Debug, Clone, Copy, PartialEq, Eq)]
pub struct HudActivated {
    /// The activated widget.
    pub entity: Entity,
}

/// A component whose drawn silhouette is narrower than its node's rounded
/// box. [`trim_hud_hits`] clears Bevy hits outside it.
pub trait HudHitShape: Component {
    /// Whether `point`, in logical pixels from the upper-left corner of a
    /// node of `size`, lands on the surface.
    fn hit(&self, theme: &Theme, size: Vec2, point: Vec2) -> bool;
}

/// The primary window's cursor in physical pixels.
fn cursor(windows: &Query<&Window, With<PrimaryWindow>>) -> Option<Vec2> {
    windows.single().ok()?.physical_cursor_position()
}

/// `cursor`, in physical window pixels, as logical pixels from the
/// upper-left corner of a laid-out node.
pub fn node_point(
    node: &ComputedNode,
    transform: &UiGlobalTransform,
    cursor: Vec2,
) -> Option<Vec2> {
    let local = transform.try_inverse()?.transform_point2(cursor);
    Some((local + node.size() * 0.5) * node.inverse_scale_factor())
}

/// Clear hits outside the silhouette of shape `S`. A press that began on the
/// surface stays held while it is dragged off it; one that began outside it
/// never counts.
pub fn trim_hud_hits<S: HudHitShape>(
    theme: Res<HudTheme>,
    windows: Query<&Window, With<PrimaryWindow>>,
    mouse: Res<ButtonInput<MouseButton>>,
    mut nodes: Query<(&S, &mut Interaction, &ComputedNode, &UiGlobalTransform)>,
) {
    let cursor = cursor(&windows);
    let press_began = mouse.just_pressed(MouseButton::Left);
    for (shape, mut interaction, node, transform) in &mut nodes {
        let check = match *interaction {
            Interaction::None => false,
            Interaction::Pressed => press_began,
            Interaction::Hovered => true,
        };
        if !check {
            continue;
        }
        let size = node.size() * node.inverse_scale_factor();
        let hit = cursor
            .and_then(|cursor| node_point(node, transform, cursor))
            .is_some_and(|point| shape.hit(&theme, size, point));
        if !hit {
            *interaction = Interaction::None;
        }
    }
}

/// A widget's interaction inputs.
type WidgetQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Interaction,
        &'static mut HudInteraction,
        Has<HudDisabled>,
        Has<HudFocusable>,
    ),
>;

/// Move focus on a press, then write each widget's [`HudInteraction`] and
/// report activations.
pub fn update_hud_interactions(
    mouse: Res<ButtonInput<MouseButton>>,
    mut focus: ResMut<HudFocus>,
    mut activated: MessageWriter<HudActivated>,
    mut widgets: WidgetQuery,
) {
    if mouse.just_pressed(MouseButton::Left) {
        let pressed = widgets
            .iter()
            .find(|(_, interaction, _, disabled, focusable)| {
                **interaction == Interaction::Pressed && *focusable && !disabled
            });
        focus.set_if_neq(HudFocus(pressed.map(|(entity, ..)| entity)));
    }
    let focus_valid = focus
        .get()
        .is_some_and(|entity| widgets.get(entity).is_ok_and(|(.., disabled, _)| !disabled));
    if !focus_valid && focus.get().is_some() {
        focus.set(None);
    }
    let released = mouse.just_released(MouseButton::Left);
    for (entity, interaction, mut state, disabled, _) in &mut widgets {
        let next = if disabled {
            HudInteraction {
                disabled: true,
                ..default()
            }
        } else {
            HudInteraction {
                hovered: *interaction != Interaction::None,
                pressed: *interaction == Interaction::Pressed,
                focused: focus.get() == Some(entity),
                disabled: false,
            }
        };
        // A quick click can press and release in one frame, when Bevy
        // reports the press and the release together.
        if released && (state.pressed || next.pressed) && next.hovered {
            activated.write(HudActivated { entity });
        }
        state.set_if_neq(next);
    }
}

/// Draw the theme's focus ring on focused widgets and hide it elsewhere.
pub fn sync_focus_rings(
    theme: Res<HudTheme>,
    mut rings: Query<(Ref<HudInteraction>, &mut Outline), With<HudFocusable>>,
) {
    let focus = &theme.focus;
    for (state, mut outline) in &mut rings {
        if !theme.is_changed() && !state.is_changed() {
            continue;
        }
        let color = if state.focused {
            ui_color(focus.ring)
        } else {
            Color::NONE
        };
        outline.set_if_neq(Outline::new(
            Val::Px(focus.width_px),
            Val::Px(focus.offset_px),
            color,
        ));
    }
}

/// A value the user sets by dragging, scrolling over, or using the arrow
/// keys on a [`DotMatrix`] slider on the same node.
///
/// Set the value with [`set_slider_value`], or write `value` directly: the
/// display follows in the same frame either way.
#[derive(Component, Debug, Clone, Copy, PartialEq)]
#[require(HudFocusable)]
pub struct HudSlider {
    /// Current value, within `min..=max` and on a step.
    pub value: f32,
    /// Lowest value.
    pub min: f32,
    /// Highest value.
    pub max: f32,
    /// Value increment; 0 for continuous values.
    pub step: f32,
}

impl HudSlider {
    /// A slider over `min..=max` in increments of `step` (0: continuous),
    /// starting at `value`.
    pub fn new(min: f32, max: f32, step: f32, value: f32) -> Self {
        let mut slider = Self {
            value: min,
            min,
            max,
            step: step.max(0.0),
        };
        slider.value = slider.snap(value);
        slider
    }

    /// `value` clamped to the range and rounded to the nearest step. NaN
    /// keeps the current value.
    pub fn snap(&self, value: f32) -> f32 {
        if value.is_nan() {
            return self.value;
        }
        let (low, high) = (self.min.min(self.max), self.min.max(self.max));
        let clamped = value.clamp(low, high);
        if self.step <= 0.0 {
            return clamped;
        }
        let steps = ((clamped - self.min) / self.step).round();
        (self.min + steps * self.step).clamp(low, high)
    }

    /// Position of the value along the range, in 0..=1.
    pub fn fraction(&self) -> f32 {
        let span = self.max - self.min;
        if span.abs() <= f32::EPSILON {
            return 0.0;
        }
        ((self.value - self.min) / span).clamp(0.0, 1.0)
    }

    /// The value at `fraction` of the range, snapped.
    pub fn value_at(&self, fraction: f32) -> f32 {
        self.snap(self.min + fraction * (self.max - self.min))
    }

    /// The change one arrow key or wheel notch makes: a step, or a
    /// hundredth of the range for continuous sliders.
    pub fn nudge(&self) -> f32 {
        if self.step > 0.0 {
            self.step
        } else {
            (self.max - self.min).abs() / 100.0
        }
    }
}

/// The user changed a slider's value.
#[derive(Message, Debug, Clone, Copy, PartialEq)]
pub struct HudSliderInput {
    /// The slider.
    pub entity: Entity,
    /// Its new value.
    pub value: f32,
}

/// Set a slider's value and move its display's fill and needle with it.
/// Returns whether the value changed. Neither component is marked changed
/// unless its contents do.
pub fn set_slider_value(
    slider: &mut Mut<HudSlider>,
    display: &mut Mut<DotMatrix>,
    value: f32,
) -> bool {
    let snapped = slider.snap(value);
    let changed = snapped != slider.value;
    if changed {
        slider.value = snapped;
    }
    show_slider(slider, display);
    changed
}

/// Make the display show the slider's value: fill and needle together.
fn show_slider(slider: &HudSlider, display: &mut Mut<DotMatrix>) {
    let fraction = slider.fraction();
    let head = match display.fill {
        MatrixFill::Fraction { head, .. } => head,
        MatrixFill::Levels(_) => MatrixHead::Cursor,
    };
    let fill = MatrixFill::Fraction { fraction, head };
    if display.fill != fill || display.marker != Some(fraction) {
        display.fill = fill;
        display.marker = Some(fraction);
    }
}

/// Keep displays in step with sliders whose value the app wrote directly.
pub fn sync_slider_displays(mut sliders: Query<(Ref<HudSlider>, Mut<DotMatrix>)>) {
    for (slider, mut display) in &mut sliders {
        if slider.is_changed() {
            show_slider(&slider, &mut display);
        }
    }
}

/// A slider with the parts its input handling reads and writes.
type SliderQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static HudInteraction,
        &'static ComputedNode,
        &'static UiGlobalTransform,
        Mut<'static, HudSlider>,
        Mut<'static, DotMatrix>,
    ),
>;

/// Follow the pointer while a slider is pressed; a press jumps to it.
pub fn drag_hud_sliders(
    windows: Query<&Window, With<PrimaryWindow>>,
    mut sliders: SliderQuery,
    mut input: MessageWriter<HudSliderInput>,
) {
    let Some(cursor) = cursor(&windows) else {
        return;
    };
    for (entity, state, node, transform, mut slider, mut display) in &mut sliders {
        if !state.pressed {
            continue;
        }
        let Some(point) = node_point(node, transform, cursor) else {
            continue;
        };
        let width = node.size().x * node.inverse_scale_factor();
        let value = slider.value_at(display.fraction_at(width, point.x));
        if set_slider_value(&mut slider, &mut display, value) {
            input.write(HudSliderInput {
                entity,
                value: slider.value,
            });
        }
    }
}

/// Wheel distance that counts as one notch for pixel-precise wheels.
const PIXELS_PER_NOTCH: f32 = 20.0;

/// Nudge the hovered slider by one step per wheel notch, up for higher.
pub fn scroll_hud_sliders(
    mut wheel: MessageReader<MouseWheel>,
    mut pending: Local<f32>,
    mut sliders: SliderQuery,
    mut input: MessageWriter<HudSliderInput>,
) {
    let notches: f32 = wheel
        .read()
        .map(|event| match event.unit {
            MouseScrollUnit::Line => event.y,
            MouseScrollUnit::Pixel => event.y / PIXELS_PER_NOTCH,
        })
        .sum();
    let hovered = sliders.iter_mut().find(|(_, state, ..)| state.hovered);
    let Some((entity, _, _, _, mut slider, mut display)) = hovered else {
        *pending = 0.0;
        return;
    };
    *pending += notches;
    let steps = pending.trunc();
    if steps == 0.0 {
        return;
    }
    *pending -= steps;
    let value = slider.value + steps * slider.nudge();
    if set_slider_value(&mut slider, &mut display, value) {
        input.write(HudSliderInput {
            entity,
            value: slider.value,
        });
    }
}

/// What a key pressed on the focused widget does.
#[derive(Debug, Clone, Copy, PartialEq)]
enum FocusKey {
    /// Move a slider by this many nudges.
    Nudge(f32),
    /// Move a slider to its lowest or highest value.
    End(bool),
    /// Activate the widget.
    Activate,
}

fn slider_key(key: &Key) -> Option<FocusKey> {
    match key {
        Key::ArrowLeft | Key::ArrowDown => Some(FocusKey::Nudge(-1.0)),
        Key::ArrowRight | Key::ArrowUp => Some(FocusKey::Nudge(1.0)),
        Key::PageDown => Some(FocusKey::Nudge(-10.0)),
        Key::PageUp => Some(FocusKey::Nudge(10.0)),
        Key::Home => Some(FocusKey::End(false)),
        Key::End => Some(FocusKey::End(true)),
        _ => None,
    }
}

fn button_key(key: &Key, repeat: bool) -> Option<FocusKey> {
    match key {
        Key::Enter | Key::Space if !repeat => Some(FocusKey::Activate),
        _ => None,
    }
}

/// Keys the focused widget handles, read by their logical meaning like the
/// keys that edit text: arrows, Page Up and Down, Home and End on a slider,
/// Enter and Space on anything else. They are taken from [`ButtonInput`]
/// before the viewer reads its key bindings, so an arrow that moves a
/// focused slider never also steps the camera, and Space on a focused key
/// does not fly up. Other keys pass through. Escape clears focus and still
/// reaches the viewer.
pub fn route_focus_keys(
    mut focus: ResMut<HudFocus>,
    mut keyboard: MessageReader<KeyboardInput>,
    mut keys: ResMut<ButtonInput<KeyCode>>,
    mut sliders: Query<(Mut<HudSlider>, Mut<DotMatrix>)>,
    mut activated: MessageWriter<HudActivated>,
    mut input: MessageWriter<HudSliderInput>,
) {
    for event in keyboard.read() {
        if event.state != ButtonState::Pressed {
            continue;
        }
        let Some(entity) = focus.get() else {
            continue;
        };
        if event.logical_key == Key::Escape {
            focus.set(None);
            continue;
        }
        let action = if sliders.contains(entity) {
            slider_key(&event.logical_key)
        } else {
            button_key(&event.logical_key, event.repeat)
        };
        let Some(action) = action else {
            continue;
        };
        keys.reset(event.key_code);
        let Ok((mut slider, mut display)) = sliders.get_mut(entity) else {
            activated.write(HudActivated { entity });
            continue;
        };
        let value = match action {
            FocusKey::Nudge(nudges) => slider.value + nudges * slider.nudge(),
            FocusKey::End(true) => slider.max,
            FocusKey::End(false) => slider.min,
            FocusKey::Activate => continue,
        };
        if set_slider_value(&mut slider, &mut display, value) {
            input.write(HudSliderInput {
                entity,
                value: slider.value,
            });
        }
    }
}

/// Whether the pointer is over an enabled slider, which takes the wheel.
pub fn pointer_over_wheel_control(sliders: &Query<&HudInteraction, With<HudSlider>>) -> bool {
    sliders.iter().any(|state| state.hovered)
}
