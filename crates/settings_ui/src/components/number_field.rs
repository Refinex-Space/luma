use std::{
    fmt::Display,
    num::{NonZero, NonZeroU32, NonZeroU64},
    rc::Rc,
    str::FromStr,
};

use editor::Editor;
use gpui::{
    AccessibleAction, ClickEvent, Entity, FocusHandle, Focusable, FontWeight, Modifiers, Role,
    TextAlign, TextStyleRefinement, WeakEntity,
};

use settings::{
    CenteredPaddingSettings, CodeFade, DelayMs, FontSize, FontWeightContent, InactiveOpacity,
    MinimumContrast, PixelSetting,
};
use ui::prelude::*;
use zed_actions::editor::{MoveDown, MoveUp};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NumberFieldMode {
    #[default]
    Read,
    Edit,
}

pub trait NumberFieldType: Display + Copy + Clone + Sized + PartialOrd + FromStr + 'static {
    fn default_format(value: &Self) -> String {
        format!("{}", value)
    }
    fn default_step() -> Self;
    fn large_step() -> Self;
    fn small_step() -> Self;
    fn min_value() -> Self;
    fn max_value() -> Self;
    fn saturating_add(self, rhs: Self) -> Self;
    fn saturating_sub(self, rhs: Self) -> Self;
}

macro_rules! impl_newtype_numeric_stepper_float {
    ($type:ident, $default:expr, $large:expr, $small:expr, $min:expr, $max:expr) => {
        impl NumberFieldType for $type {
            fn default_step() -> Self {
                $default.into()
            }

            fn large_step() -> Self {
                $large.into()
            }

            fn small_step() -> Self {
                $small.into()
            }

            fn min_value() -> Self {
                $min.into()
            }

            fn max_value() -> Self {
                $max.into()
            }

            fn saturating_add(self, rhs: Self) -> Self {
                $type((self.0 + rhs.0).min(Self::max_value().0))
            }

            fn saturating_sub(self, rhs: Self) -> Self {
                $type((self.0 - rhs.0).max(Self::min_value().0))
            }
        }
    };
}

macro_rules! impl_newtype_numeric_stepper_int {
    ($type:ident, $default:expr, $large:expr, $small:expr, $min:expr, $max:expr) => {
        impl NumberFieldType for $type {
            fn default_step() -> Self {
                $default.into()
            }

            fn large_step() -> Self {
                $large.into()
            }

            fn small_step() -> Self {
                $small.into()
            }

            fn min_value() -> Self {
                $min.into()
            }

            fn max_value() -> Self {
                $max.into()
            }

            fn saturating_add(self, rhs: Self) -> Self {
                $type(self.0.saturating_add(rhs.0).min(Self::max_value().0))
            }

            fn saturating_sub(self, rhs: Self) -> Self {
                $type(self.0.saturating_sub(rhs.0).max(Self::min_value().0))
            }
        }
    };
}

#[rustfmt::skip]
impl_newtype_numeric_stepper_float!(FontWeight, 50., 100., 10., FontWeight::THIN, FontWeight::BLACK);
impl_newtype_numeric_stepper_float!(
    FontWeightContent,
    50.,
    100.,
    10.,
    FontWeightContent::THIN,
    FontWeightContent::BLACK
);
impl_newtype_numeric_stepper_float!(CodeFade, 0.1, 0.2, 0.05, 0.0, 0.9);
impl_newtype_numeric_stepper_float!(FontSize, 1.0, 4.0, 0.5, 6.0, 72.0);
impl_newtype_numeric_stepper_float!(InactiveOpacity, 0.1, 0.2, 0.05, 0.0, 1.0);
impl_newtype_numeric_stepper_float!(MinimumContrast, 1., 10., 0.5, 0.0, 106.0);
impl_newtype_numeric_stepper_float!(PixelSetting, 1.0, 10.0, 0.5, 0.0, f32::MAX);
impl_newtype_numeric_stepper_int!(DelayMs, 100, 500, 10, 0, 2000);
impl_newtype_numeric_stepper_float!(
    CenteredPaddingSettings,
    0.05,
    0.2,
    0.1,
    CenteredPaddingSettings::MIN_PADDING,
    CenteredPaddingSettings::MAX_PADDING
);

macro_rules! impl_numeric_stepper_int {
    ($type:ident) => {
        impl NumberFieldType for $type {
            fn default_step() -> Self {
                1
            }

            fn large_step() -> Self {
                10
            }

            fn small_step() -> Self {
                1
            }

            fn min_value() -> Self {
                <$type>::MIN
            }

            fn max_value() -> Self {
                <$type>::MAX
            }

            fn saturating_add(self, rhs: Self) -> Self {
                self.saturating_add(rhs)
            }

            fn saturating_sub(self, rhs: Self) -> Self {
                self.saturating_sub(rhs)
            }
        }
    };
}

macro_rules! impl_numeric_stepper_nonzero_int {
    ($nonzero:ty, $inner:ty) => {
        impl NumberFieldType for $nonzero {
            fn default_step() -> Self {
                <$nonzero>::new(1).unwrap()
            }

            fn large_step() -> Self {
                <$nonzero>::new(10).unwrap()
            }

            fn small_step() -> Self {
                <$nonzero>::new(1).unwrap()
            }

            fn min_value() -> Self {
                <$nonzero>::MIN
            }

            fn max_value() -> Self {
                <$nonzero>::MAX
            }

            fn saturating_add(self, rhs: Self) -> Self {
                let result = self.get().saturating_add(rhs.get());
                <$nonzero>::new(result.max(1)).unwrap()
            }

            fn saturating_sub(self, rhs: Self) -> Self {
                let result = self.get().saturating_sub(rhs.get()).max(1);
                <$nonzero>::new(result).unwrap()
            }
        }
    };
}

macro_rules! impl_numeric_stepper_float {
    ($type:ident) => {
        impl NumberFieldType for $type {
            fn default_format(value: &Self) -> String {
                format!("{:.2}", value)
            }

            fn default_step() -> Self {
                1.0
            }

            fn large_step() -> Self {
                10.0
            }

            fn small_step() -> Self {
                0.1
            }

            fn min_value() -> Self {
                <$type>::MIN
            }

            fn max_value() -> Self {
                <$type>::MAX
            }

            fn saturating_add(self, rhs: Self) -> Self {
                (self + rhs).clamp(Self::min_value(), Self::max_value())
            }

            fn saturating_sub(self, rhs: Self) -> Self {
                (self - rhs).clamp(Self::min_value(), Self::max_value())
            }
        }
    };
}

impl_numeric_stepper_float!(f32);
impl_numeric_stepper_float!(f64);
impl_numeric_stepper_int!(isize);
impl_numeric_stepper_int!(usize);
impl_numeric_stepper_int!(i32);
impl_numeric_stepper_int!(u32);
impl_numeric_stepper_int!(i64);
impl_numeric_stepper_int!(u64);

impl_numeric_stepper_nonzero_int!(NonZeroU32, u32);
impl_numeric_stepper_nonzero_int!(NonZeroU64, u64);
impl_numeric_stepper_nonzero_int!(NonZero<usize>, usize);

type OnChangeCallback<T> = Rc<dyn Fn(&T, &mut Window, &mut App) + 'static>;
type OnInputCallback<T> = Rc<dyn Fn(String, Option<T>, &mut Window, &mut App)>;
type StepCallback = Rc<dyn Fn(ValueChangeDirection, Modifiers, &mut Window, &mut App)>;

#[derive(Clone)]
struct EditorActions<T> {
    on_change: OnChangeCallback<T>,
    on_input: Option<OnInputCallback<T>>,
    step: StepCallback,
    min: T,
    max: T,
}

struct SyncedValue<T> {
    value: Option<T>,
    invalid_text: Option<String>,
    // Editor::set_text also emits Edited. Remember the text before setting it
    // so a step, accessibility action or reset cannot masquerade as typing.
    editor_text: String,
}

#[derive(IntoElement, RegisterComponent)]
pub struct NumberField<T: NumberFieldType = usize> {
    id: ElementId,
    value: T,
    focus_handle: FocusHandle,
    mode: Entity<NumberFieldMode>,
    /// Stores a weak reference to the editor when in edit mode, so buttons can update its text
    edit_editor: Entity<Option<WeakEntity<Editor>>>,
    editor_actions: Entity<Option<EditorActions<T>>>,
    synced: Entity<SyncedValue<T>>,
    on_input: Option<OnInputCallback<T>>,
    invalid_text: Option<String>,
    format: Box<dyn FnOnce(&T) -> String>,
    large_step: T,
    small_step: T,
    step: T,
    min_value: T,
    max_value: T,
    on_reset: Option<Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>>,
    on_change: Rc<dyn Fn(&T, &mut Window, &mut App) + 'static>,
    tab_index: Option<isize>,
    aria_label: Option<SharedString>,
    aria_description: Option<SharedString>,
}

impl<T: NumberFieldType> NumberField<T> {
    pub fn new(id: impl Into<ElementId>, value: T, window: &mut Window, cx: &mut App) -> Self {
        let id = id.into();

        let (mode, focus_handle, edit_editor, editor_actions, synced) =
            window.with_id(id.clone(), |window| {
                let mode = window.use_state(cx, |_, _| NumberFieldMode::default());
                let focus_handle = window.use_state(cx, |_, cx| cx.focus_handle());
                let edit_editor = window.use_state(cx, |_, _| None);
                let editor_actions = window.use_state(cx, |_, _| None);
                let synced = window.use_state(cx, |_, _| SyncedValue {
                    value: None,
                    invalid_text: None,
                    editor_text: String::new(),
                });
                (mode, focus_handle, edit_editor, editor_actions, synced)
            });

        Self {
            id,
            mode,
            edit_editor,
            editor_actions,
            synced,
            on_input: None,
            invalid_text: None,
            value,
            focus_handle: focus_handle.read(cx).clone(),
            format: Box::new(T::default_format),
            large_step: T::large_step(),
            step: T::default_step(),
            small_step: T::small_step(),
            min_value: T::min_value(),
            max_value: T::max_value(),
            on_reset: None,
            on_change: Rc::new(|_, _, _| {}),
            tab_index: None,
            aria_label: None,
            aria_description: None,
        }
    }

    pub fn min(mut self, min: T) -> Self {
        self.min_value = min;
        self
    }

    pub fn max(mut self, max: T) -> Self {
        self.max_value = max;
        self
    }

    pub fn mode(self, mode: NumberFieldMode, cx: &mut App) -> Self {
        self.mode.write(cx, mode);
        self
    }

    pub fn tab_index(mut self, tab_index: isize) -> Self {
        self.tab_index = Some(tab_index);
        self
    }

    pub fn on_change(mut self, on_change: impl Fn(&T, &mut Window, &mut App) + 'static) -> Self {
        self.on_change = Rc::new(on_change);
        self
    }

    /// Sets the label announced by assistive technology.
    pub fn aria_label(mut self, label: impl Into<SharedString>) -> Self {
        self.aria_label = Some(label.into());
        self
    }

    /// Sets the supplementary description announced by assistive technology
    /// after the field's name, role, and value.
    pub fn aria_description(mut self, description: impl Into<SharedString>) -> Self {
        self.aria_description = Some(description.into());
        self
    }

    /// Reports edits immediately, including incomplete values. The owner keeps
    /// invalid text while a virtualized settings row is off screen.
    pub(crate) fn draft(
        mut self,
        invalid_text: Option<&str>,
        on_input: impl Fn(String, Option<T>, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.invalid_text = invalid_text.map(str::to_owned);
        self.on_input = Some(Rc::new(on_input));
        self
    }

    fn edit_control(&self, window: &mut Window, cx: &mut App) -> AnyElement {
        let expected_text = self
            .invalid_text
            .clone()
            .unwrap_or_else(|| self.value.to_string());
        let editor = window.use_keyed_state((self.id.clone(), "numeric-editor-state"), cx, {
            let synced = self.synced.clone();
            |window, cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_text_style_refinement(TextStyleRefinement {
                    color: Some(cx.theme().colors().text),
                    text_align: Some(TextAlign::Center),
                    ..Default::default()
                });
                synced.update(cx, |state, _| state.editor_text.clone_from(&expected_text));
                editor.set_text(expected_text.clone(), window, cx);
                let editor_weak = cx.entity().downgrade();
                self.edit_editor.update(cx, |state, _| {
                    *state = Some(editor_weak);
                });
                let step = {
                    let actions = self.editor_actions.clone();
                    let editor = cx.weak_entity();
                    move |direction, window: &mut Window, cx: &mut App| {
                        let Some(actions) = actions.read(cx).clone() else {
                            return;
                        };
                        if actions.on_input.is_none()
                            && !editor
                                .upgrade()
                                .is_some_and(|editor| editor.read(cx).text(cx).parse::<T>().is_ok())
                        {
                            return;
                        }
                        (actions.step)(direction, window.modifiers(), window, cx);
                    }
                };
                editor
                    .register_action::<MoveUp>({
                        let step = step.clone();
                        move |_, window, cx| step(ValueChangeDirection::Increment, window, cx)
                    })
                    .detach();
                editor
                    .register_action::<MoveDown>(move |_, window, cx| {
                        step(ValueChangeDirection::Decrement, window, cx)
                    })
                    .detach();
                cx.subscribe_in(&cx.entity(), window, {
                    let actions = self.editor_actions.clone();
                    move |editor, _, event: &editor::EditorEvent, window, cx| {
                        if !matches!(event, editor::EditorEvent::Edited { .. })
                            || !editor.is_focused(window)
                        {
                            return;
                        }
                        let Some(EditorActions {
                            on_input: Some(input),
                            min,
                            max,
                            ..
                        }) = actions.read(cx).clone()
                        else {
                            return;
                        };
                        let text = editor.text(cx);
                        if text != synced.read(cx).editor_text {
                            synced.update(cx, |state, _| state.editor_text.clone_from(&text));
                            let parsed = parse_draft(&text, min, max);
                            input(text, parsed, window, cx);
                        }
                    }
                })
                .detach();
                cx.on_focus_out(&editor.focus_handle(cx), window, {
                    let actions = self.editor_actions.clone();
                    move |editor, _, window, cx| {
                        if let Some(EditorActions {
                            on_input: None,
                            on_change,
                            min,
                            max,
                            ..
                        }) = actions.read(cx).clone()
                            && let Ok(value) = editor.text(cx).parse::<T>()
                        {
                            on_change(&clamp(value, min, max), window, cx);
                        }
                    }
                })
                .detach();
                editor
            }
        });
        let focus_handle = editor.focus_handle(cx);
        let is_focused = focus_handle.is_focused(window);
        let is_draft = self.on_input.is_some();
        if is_draft || !is_focused {
            let current = editor.read(cx).text(cx);
            let last = self.synced.read(cx);
            let changed = last.value != Some(self.value) || last.invalid_text != self.invalid_text;
            let parsed = current.parse::<T>().ok();
            let should_sync = if is_draft {
                // Preserve partial decimal edits such as "17." while
                // the owner echoes the equivalent numeric value.
                !is_focused
                    || (changed && (self.invalid_text.is_some() || parsed != Some(self.value)))
            } else {
                changed || parsed.is_none_or(|value| value == self.value)
            };
            self.synced.update(cx, |state, _| {
                state.value = Some(self.value);
                state.invalid_text.clone_from(&self.invalid_text);
                if should_sync {
                    state.editor_text.clone_from(&expected_text);
                }
            });
            if should_sync && current != expected_text {
                editor.update(cx, |editor, cx| {
                    editor.set_text(expected_text, window, cx);
                });
            }
        }
        let focus_handle = if self.tab_index.is_some() {
            focus_handle.tab_index(0isize).tab_stop(true)
        } else {
            focus_handle
        };
        h_flex()
            .id((self.id.clone(), "editor"))
            .role(Role::TextInput)
            .when_some(self.aria_label.clone(), |this, label| {
                this.aria_label(label)
            })
            .when_some(self.aria_description.clone(), |this, description| {
                this.aria_description(description)
            })
            .flex_1()
            .h_full()
            .track_focus(&focus_handle)
            .when(is_focused, |this| {
                this.border_1()
                    .border_color(cx.theme().colors().border_focused)
            })
            .child(editor)
            .on_action::<menu::Confirm>(|_, window, cx| window.blur(cx))
            .into_any_element()
    }
}

#[derive(Clone, Copy)]
enum ValueChangeDirection {
    Increment,
    Decrement,
}

fn clamp<T: PartialOrd>(value: T, min: T, max: T) -> T {
    if value < min {
        min
    } else if value > max {
        max
    } else {
        value
    }
}

fn parse_draft<T: NumberFieldType>(text: &str, min: T, max: T) -> Option<T> {
    let value = text.parse::<T>().ok()?;
    // A pair of positive comparisons rejects unordered values such as NaN.
    (value >= min && value <= max && text.parse::<f64>().ok().is_none_or(f64::is_finite))
        .then_some(value)
}

/// Best-effort conversion of a numeric field value to `f64` for reporting to
/// assistive technology. Goes through the `Display` representation because
/// `NumberFieldType` has no general numeric conversion.
fn a11y_numeric_value(value: &impl Display) -> Option<f64> {
    format!("{}", value).parse::<f64>().ok()
}

/// Best-effort conversion of an assistive-technology-provided `f64` back into
/// a field value. Falls back to the rounded value for integer field types.
fn a11y_value_to_field_value<T: NumberFieldType>(value: f64) -> Option<T> {
    format!("{}", value)
        .parse::<T>()
        .ok()
        .or_else(|| format!("{}", value.round()).parse::<T>().ok())
}

impl<T: NumberFieldType> RenderOnce for NumberField<T> {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let is_edit_mode = matches!(*self.mode.read(cx), NumberFieldMode::Edit);
        let is_draft = self.on_input.is_some();

        let get_step = {
            let large_step = self.large_step;
            let step = self.step;
            let small_step = self.small_step;
            move |modifiers: Modifiers| -> T {
                if modifiers.shift {
                    large_step
                } else if modifiers.alt {
                    small_step
                } else {
                    step
                }
            }
        };

        let clamp_value = move |value| clamp(value, self.min_value, self.max_value);

        let change_value = {
            move |current: T, step: T, direction: ValueChangeDirection| -> T {
                let new_value = match direction {
                    ValueChangeDirection::Increment => current.saturating_add(step),
                    ValueChangeDirection::Decrement => current.saturating_sub(step),
                };
                clamp_value(new_value)
            }
        };

        let get_current_value = {
            let value = self.value;
            let edit_editor = self.edit_editor.clone();

            Rc::new(move |cx: &App| -> T {
                if !is_edit_mode {
                    return value;
                }
                edit_editor
                    .read(cx)
                    .as_ref()
                    .and_then(|weak| weak.upgrade())
                    .and_then(|editor| {
                        let text = editor.read(cx).text(cx);
                        if is_draft {
                            parse_draft(&text, self.min_value, self.max_value)
                        } else {
                            text.parse::<T>().ok()
                        }
                    })
                    .unwrap_or(value)
            })
        };

        let commit_value = {
            let edit_editor = self.edit_editor.clone();
            let synced = self.synced.clone();
            let on_change = self.on_change.clone();
            let on_input = self.on_input.clone();

            Rc::new(move |new_value: T, window: &mut Window, cx: &mut App| {
                let text = new_value.to_string();
                if is_edit_mode
                    && let Some(editor) = edit_editor
                        .read(cx)
                        .as_ref()
                        .and_then(|weak| weak.upgrade())
                {
                    synced.update(cx, |state, _| state.editor_text.clone_from(&text));
                    editor.update(cx, |editor, cx| {
                        editor.set_text(text.clone(), window, cx);
                    });
                }
                if let Some(on_input) = &on_input {
                    on_input(text, Some(new_value), window, cx);
                } else {
                    on_change(&new_value, window, cx);
                }
            })
        };

        let step_value: StepCallback = {
            let commit_value = commit_value.clone();
            Rc::new(move |direction, modifiers, window, cx| {
                let new_value = change_value(get_current_value(cx), get_step(modifiers), direction);
                commit_value(new_value, window, cx);
            })
        };

        self.editor_actions.update(cx, |actions, _| {
            *actions = Some(EditorActions {
                on_change: self.on_change.clone(),
                on_input: self.on_input.clone(),
                step: step_value.clone(),
                min: self.min_value,
                max: self.max_value,
            });
        });

        let set_value = move |raw_value: f64, window: &mut Window, cx: &mut App| {
            if is_draft && !raw_value.is_finite() {
                return;
            }
            if let Some(parsed) = a11y_value_to_field_value::<T>(raw_value) {
                commit_value(clamp_value(parsed), window, cx);
            }
        };

        let value_control = if is_edit_mode {
            self.edit_control(window, cx)
        } else {
            h_flex()
                .px_1()
                .flex_1()
                .justify_center()
                .child(Label::new((self.format)(&self.value)).color(Color::Muted))
                .into_any_element()
        };
        let bg_color = cx.theme().colors().surface_background;
        let hover_bg_color = cx.theme().colors().element_hover;

        let border_color = cx.theme().colors().border_variant;
        let focus_border_color = cx.theme().colors().border_focused;

        let base_button = |icon: IconName| {
            h_flex()
                .cursor_pointer()
                .p_1p5()
                .size_full()
                .justify_center()
                .overflow_hidden()
                .border_1()
                .border_color(border_color)
                .bg(bg_color)
                .hover(|s| s.bg(hover_bg_color))
                .focus_visible(|s| s.border_color(focus_border_color).bg(hover_bg_color))
                .child(Icon::new(icon).size(IconSize::Small))
        };

        h_flex()
            .id(self.id.clone())
            .debug_selector({
                let id = self.id.clone();
                move || id.to_string()
            })
            .role(Role::SpinButton)
            .when_some(self.aria_label.clone(), |this, label| {
                this.aria_label(label)
            })
            .when_some(self.aria_description.clone(), |this, description| {
                this.aria_description(description)
            })
            .when_some(self.invalid_text.clone(), |this, text| {
                this.aria_value(text)
            })
            .when_some(
                self.invalid_text
                    .is_none()
                    .then(|| a11y_numeric_value(&self.value))
                    .flatten(),
                |this, value| this.aria_numeric_value(value),
            )
            .when_some(a11y_numeric_value(&self.min_value), |this, min| {
                this.aria_min_numeric_value(min)
            })
            .when_some(a11y_numeric_value(&self.max_value), |this, max| {
                this.aria_max_numeric_value(max)
            })
            .when_some(a11y_numeric_value(&self.step), |this, step| {
                this.aria_numeric_value_step(step)
            })
            // Some assistive technology (e.g. Orca via AT-SPI's Value
            // interface) can only set an absolute value, while other screen
            // readers dispatch Increment/Decrement, so support all three.
            .on_a11y_action(AccessibleAction::SetValue, {
                move |data, window, cx| {
                    if let Some(gpui::accesskit::ActionData::NumericValue(value)) = data {
                        set_value(*value, window, cx);
                    }
                }
            })
            .on_a11y_action(AccessibleAction::Increment, {
                let step_value = step_value.clone();
                move |_, window, cx| {
                    step_value(
                        ValueChangeDirection::Increment,
                        Modifiers::default(),
                        window,
                        cx,
                    );
                }
            })
            .on_a11y_action(AccessibleAction::Decrement, {
                let step_value = step_value.clone();
                move |_, window, cx| {
                    step_value(
                        ValueChangeDirection::Decrement,
                        Modifiers::default(),
                        window,
                        cx,
                    );
                }
            })
            .track_focus(&self.focus_handle)
            .gap_1()
            .when_some(self.on_reset, |this, on_reset| {
                this.child(
                    IconButton::new("reset", IconName::RotateCcw)
                        .icon_size(IconSize::Small)
                        .aria_label(ui::t("Reset to Default"))
                        .when_some(self.tab_index, |this, _| this.tab_index(0isize))
                        .on_click(on_reset),
                )
            })
            .child({
                h_flex()
                    .map(|decrement| {
                        let decrement_handler = {
                            let step_value = step_value.clone();

                            move |click: &ClickEvent, window: &mut Window, cx: &mut App| {
                                step_value(
                                    ValueChangeDirection::Decrement,
                                    click.modifiers(),
                                    window,
                                    cx,
                                );
                            }
                        };

                        decrement.child(
                            base_button(IconName::Dash)
                                .id((self.id.clone(), "decrement_button"))
                                .role(Role::Button)
                                .aria_label(ui::t("Decrement"))
                                .rounded_tl_sm()
                                .rounded_bl_sm()
                                .when_some(self.tab_index, |this, _| this.tab_index(0isize))
                                .on_click(decrement_handler),
                        )
                    })
                    .child({
                        h_flex()
                            .min_w_16()
                            .w_full()
                            .self_stretch()
                            .border_y_1()
                            .border_color(border_color)
                            .bg(bg_color)
                            .in_focus(|this| this.border_color(focus_border_color))
                            .child(value_control)
                    })
                    .map(|increment| {
                        let increment_handler = {
                            let step_value = step_value.clone();

                            move |click: &ClickEvent, window: &mut Window, cx: &mut App| {
                                step_value(
                                    ValueChangeDirection::Increment,
                                    click.modifiers(),
                                    window,
                                    cx,
                                );
                            }
                        };

                        increment.child(
                            base_button(IconName::Plus)
                                .id((self.id.clone(), "increment_button"))
                                .role(Role::Button)
                                .aria_label(ui::t("Increment"))
                                .rounded_tr_sm()
                                .rounded_br_sm()
                                .when_some(self.tab_index, |this, _| this.tab_index(0isize))
                                .on_click(increment_handler),
                        )
                    })
            })
    }
}

impl Component for NumberField<usize> {
    fn scope() -> ComponentScope {
        ComponentScope::Input
    }

    fn name() -> &'static str {
        "Number Field"
    }

    fn description() -> &'static str {
        "A numeric input element with increment and decrement buttons."
    }

    fn preview(window: &mut Window, cx: &mut App) -> AnyElement {
        let default_ex = window.use_state(cx, |_, _| 100.0);
        let edit_ex = window.use_state(cx, |_, _| 500.0);

        v_flex()
            .gap_6()
            .children(vec![
                single_example(
                    "Button-Only Number Field",
                    NumberField::new("number-field", *default_ex.read(cx), window, cx)
                        .on_change({
                            let default_ex = default_ex.clone();
                            move |value, _, cx| default_ex.write(cx, *value)
                        })
                        .min(1.0)
                        .max(100.0)
                        .into_any_element(),
                ),
                single_example(
                    "Editable Number Field",
                    NumberField::new("editable-number-field", *edit_ex.read(cx), window, cx)
                        .on_change({
                            let edit_ex = edit_ex.clone();
                            move |value, _, cx| edit_ex.write(cx, *value)
                        })
                        .min(100.0)
                        .max(500.0)
                        .mode(NumberFieldMode::Edit, cx)
                        .into_any_element(),
                ),
            ])
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};

    #[test]
    fn number_draft_checks_range_and_finiteness_without_clamping() {
        for raw in ["", "-", "NaN", "-inf", "inf", "1e99", "5.99", "72.01"] {
            assert!(
                parse_draft(raw, FontSize(6.), FontSize(72.)).is_none(),
                "{raw}"
            );
        }
        for raw in ["6", "17.", "17.5", "72"] {
            assert_eq!(
                parse_draft(raw, FontSize(6.), FontSize(72.)),
                raw.parse().ok()
            );
        }
        assert_eq!(
            parse_draft("20ms", DelayMs(0), DelayMs(50)),
            Some(DelayMs(20))
        );
        assert_eq!(parse_draft("0", NonZeroU32::MIN, NonZeroU32::MAX), None);
    }

    struct Preview {
        value: f32,
        invalid: Option<String>,
        revision: usize,
        inputs: Vec<(usize, String, Option<f32>)>,
        changes: Vec<f32>,
        editor: Option<Entity<Option<WeakEntity<Editor>>>>,
        visible: bool,
        draft: bool,
    }

    impl Render for Preview {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            if !self.visible {
                self.editor = None;
                return h_flex();
            }
            let revision = self.revision;
            let owner = cx.weak_entity();
            let field = NumberField::new("draft-number", self.value, window, cx)
                .min(1.)
                .max(20.)
                .mode(NumberFieldMode::Edit, cx)
                .on_change(move |value, _, cx| {
                    owner
                        .update(cx, |view, _| view.changes.push(*value))
                        .expect("preview");
                });
            self.editor = Some(field.edit_editor.clone());
            let owner = cx.weak_entity();
            let field = field.when(self.draft, |field| {
                field.draft(self.invalid.as_deref(), move |text, value, _, cx| {
                    owner
                        .update(cx, |view, cx| {
                            view.invalid = value.is_none().then(|| text.clone());
                            if let Some(value) = value {
                                view.value = value;
                            }
                            view.inputs.push((revision, text, value));
                            cx.notify();
                        })
                        .expect("preview");
                })
            });
            h_flex().w(px(200.)).child(field)
        }
    }

    #[gpui::test]
    async fn number_draft_survives_blur_and_recreation_and_steps_once(cx: &mut TestAppContext) {
        let (_workspace, _) = crate::test::keymap_settings_source(cx).await;
        cx.update(|cx| {
            let keys = settings::KeymapFile::load_asset_allow_partial_failure(
                settings::DEFAULT_KEYMAP_PATH,
                cx,
            )
            .expect("platform keymap");
            cx.bind_keys(keys);
        });
        let (preview, view) = cx.add_window_view(|window, _| {
            window.activate_window();
            Preview {
                value: 10.,
                invalid: None,
                inputs: Vec::new(),
                revision: 0,
                changes: Vec::new(),
                editor: None,
                visible: true,
                draft: true,
            }
        });
        view.simulate_accessibility_activation();
        view.run_until_parked();
        let editor = |view: &VisualTestContext| {
            preview.read_with(view, |preview, cx| {
                preview
                    .editor
                    .as_ref()
                    .expect("mounted")
                    .read(cx)
                    .as_ref()
                    .and_then(WeakEntity::upgrade)
                    .expect("editor")
            })
        };
        let focus = |view: &mut VisualTestContext| {
            let handle = editor(view);
            view.update(|window, cx| handle.focus_handle(cx).focus(window, cx));
        };
        let select_all = if cfg!(target_os = "macos") {
            "cmd-a"
        } else {
            "ctrl-a"
        };
        focus(view);
        view.update(|window, cx| window.blur(cx));
        view.run_until_parked();
        preview.read_with(view, |view, _| {
            assert!(view.inputs.is_empty() && view.changes.is_empty())
        });
        focus(view);
        view.simulate_keystrokes(select_all);
        view.simulate_input("NaN");
        view.update(|window, cx| window.blur(cx));
        view.run_until_parked();
        assert_eq!(
            editor(view).read_with(view, |editor, cx| editor.text(cx)),
            "NaN"
        );
        view.update(|window, _| {
            let tree: serde_json::Value =
                serde_json::from_str(&window.debug_a11y_tree_json().expect("accessibility tree"))
                    .expect("valid tree");
            let spin = tree["nodes"]
                .as_object()
                .expect("nodes")
                .values()
                .map(|node| &node["aria"])
                .find(|aria| aria["role"] == "SpinButton")
                .expect("number control");
            assert_eq!(spin["value"], "NaN");
            assert!(spin.get("numeric_value").is_none());
            let actions = spin["on_action"].as_array().expect("number actions");
            for action in ["Increment", "Decrement", "SetValue"] {
                assert!(actions.iter().any(|name| name == action));
            }
        });
        let first = editor(view).entity_id();
        for visible in [false, true] {
            preview.update(view, |preview, cx| {
                preview.visible = visible;
                cx.notify();
            });
            view.run_until_parked();
        }
        assert_ne!(first, editor(view).entity_id());
        assert_eq!(
            editor(view).read_with(view, |editor, cx| editor.text(cx)),
            "NaN"
        );
        focus(view);
        preview.update(view, |preview, cx| {
            preview.revision = 1;
            cx.notify();
        });
        view.run_until_parked();
        view.dispatch_action(MoveUp);
        view.run_until_parked();
        preview.read_with(view, |preview, _| {
            assert_eq!(preview.inputs.len(), 4);
            assert_eq!(preview.inputs.last(), Some(&(1, "11".into(), Some(11.))));
            assert!(preview.changes.is_empty());
        });
        view.dispatch_action(MoveDown);
        view.run_until_parked();
        view.simulate_keystrokes(select_all);
        view.simulate_input("-");
        let bounds = view.debug_bounds("draft-number").expect("number");
        view.simulate_click(
            gpui::point(bounds.right() - px(10.), bounds.center().y),
            gpui::Modifiers::none(),
        );
        view.run_until_parked();
        preview.read_with(view, |preview, _| {
            assert_eq!(preview.inputs.len(), 7);
            assert_eq!(preview.inputs.last(), Some(&(1, "11".into(), Some(11.))));
            assert!(preview.changes.is_empty());
        });
        focus(view);
        view.simulate_keystrokes(select_all);
        view.simulate_input("-");
        preview.update(view, |preview, cx| {
            preview.invalid = None;
            cx.notify();
        });
        view.run_until_parked();
        assert_eq!(
            editor(view).read_with(view, |editor, cx| editor.text(cx)),
            "11"
        );
        preview.read_with(view, |preview, _| assert_eq!(preview.inputs.len(), 8));
        preview.update(view, |preview, cx| {
            preview.draft = false;
            cx.notify();
        });
        view.run_until_parked();
        view.simulate_keystrokes(select_all);
        view.simulate_input("25");
        view.update(|window, cx| window.blur(cx));
        view.run_until_parked();
        preview.read_with(view, |preview, _| {
            assert_eq!(preview.changes, [20.]);
            assert_eq!(preview.inputs.len(), 8);
        });
    }
}
