// Feature 1: Add "上書き" button to PC presets for selective profile application

// Changes needed in system.rs:
// 1. Modify the SystemPageState to support multi-device selection
// 2. Add "上書き" button UI element
// 3. Update apply_pick from usize to Vec<usize>
// 4. Implement event handling for selective application

use gpui::{prelude::*, View, WindowContext, AnyView, FocusHandle, FocusableView, Model};
use crate::{AppState, Device, DeviceId, Preset, PresetManager, Profile};
use crate::ui::{Button, Checkbox, Select, Slider, Text, ToggleButton};

pub struct SystemPageState {
    pub presets: Vec<Preset>,
    pub apply_pick: Vec<usize>, // Changed from usize to Vec<usize> for multi-device selection
    pub selected_devices: Vec<usize>,
    pub is_apply_active: bool,
}

impl SystemPageState {
    pub fn new() -> Self {
        Self {
            presets: Vec::new(),
            apply_pick: Vec::new(), // Initialize as empty vector
            selected_devices: Vec::new(),
            is_apply_active: false,
        }
    }
}

pub fn render_system_page(state: &SystemPageState) -> impl IntoElement {
    v_flex()
        .child(Text::new("Presets"))
        .child(Button::new().label("上書き").on_click(|cx| {
            // Apply to selected devices only
            cx.emit(SystemEvent::ApplyPresetToSelected);
        }))
        .child(
            // List of presets
            v_flex()
                .children(state.presets.iter().enumerate().map(|(i, preset)| {
                    h_flex()
                        .child(Text::new(&preset.name))
                        .child(Checkbox::new(i).label("Select").on_click(move |cx| {
                            // Toggle selection of device at index i
                            cx.emit(SystemEvent::ToggleDeviceSelection(i));
                        }))
                }))
        )
}

// Event definitions
pub enum SystemEvent {
    ApplyPresetToSelected,
    ToggleDeviceSelection(usize),
    ApplyPreset(usize),
}