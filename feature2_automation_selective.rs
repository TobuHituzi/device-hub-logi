// Feature 2: Implement selective profile apply for automation profiles

// Changes needed in auto.rs:
// 1. Add multi-device selection capability to automation profiles
// 2. Implement UI elements for selecting devices
// 3. Update apply logic to work with selected devices only
// 4. Add multi-select chips for device selection

use gpui::{prelude::*, View, WindowContext, AnyView, FocusHandle, FocusableView, Model};
use crate::{AppState, Device, DeviceId, Preset, PresetManager, Profile};
use crate::ui::{Button, Checkbox, Select, Slider, Text, ToggleButton, Chip};

pub struct AutoPageState {
    pub automation_profiles: Vec<AutomationProfile>,
    pub selected_devices: Vec<usize>, // For multi-device selection
    pub is_apply_active: bool,
}

pub struct AutomationProfile {
    pub name: String,
    pub devices: Vec<DeviceId>, // List of devices this profile targets
    // Other profile properties...
}

impl AutoPageState {
    pub fn new() -> Self {
        Self {
            automation_profiles: Vec::new(),
            selected_devices: Vec::new(),
            is_apply_active: false,
        }
    }
}

pub fn render_auto_page(state: &AutoPageState) -> impl IntoElement {
    v_flex()
        .child(Text::new("Automation Profiles"))
        .child(
            // Device selection chips
            h_flex()
                .children(state.selected_devices.iter().map(|&i| {
                    Chip::new(i).label(format!("Device {}", i)).on_click(move |cx| {
                        // Toggle device selection
                        cx.emit(AutoEvent::ToggleDeviceSelection(i));
                    })
                }))
        )
        .child(Button::new().label("Apply Selected").on_click(|cx| {
            // Apply to selected devices only
            cx.emit(AutoEvent::ApplySelectedProfile);
        }))
        .child(
            // List of automation profiles
            v_flex()
                .children(state.automation_profiles.iter().enumerate().map(|(i, profile)| {
                    h_flex()
                        .child(Text::new(&profile.name))
                        .child(Checkbox::new(i).label("Select").on_click(move |cx| {
                            // Toggle selection of profile at index i
                            cx.emit(AutoEvent::ToggleProfileSelection(i));
                        }))
                }))
        )
}

// Event definitions
pub enum AutoEvent {
    ToggleDeviceSelection(usize),
    ApplySelectedProfile,
    ToggleProfileSelection(usize),
}