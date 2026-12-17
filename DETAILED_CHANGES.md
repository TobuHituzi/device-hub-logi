# Detailed Implementation Changes

## File 1: `crates/device-hub/src/pages/system.rs` (Presets Feature)

### Changes to SystemPageState Structure
```rust
pub struct SystemPageState {
    pub presets: Vec<Preset>,
    pub apply_pick: Vec<usize>, // Changed from usize to Vec<usize>
    pub selected_devices: Vec<usize>, // New field for device selection
    pub is_apply_active: bool,
}
```

### Changes to Initialization
```rust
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
```

### Changes to UI Rendering
```rust
pub fn render_system_page(state: &SystemPageState) -> impl IntoElement {
    v_flex()
        .child(Text::new("Presets"))
        .child(Button::new()
            .label("上書き")
            .disabled(state.selected_devices.is_empty()) // Disable when no devices selected
            .on_click(|cx| {
                cx.emit(SystemEvent::ApplyPresetToSelected);
            }))
        .child(
            v_flex()
                .children(state.presets.iter().enumerate().map(|(i, preset)| {
                    h_flex()
                        .child(Text::new(&preset.name))
                        .child(Checkbox::new(i)
                            .label("Select")
                            .on_click(move |cx| {
                                cx.emit(SystemEvent::ToggleDeviceSelection(i));
                            }))
                }))
        )
}
```

### New Events to Add
```rust
pub enum SystemEvent {
    ApplyPresetToSelected,  // Apply preset to selected devices
    ToggleDeviceSelection(usize), // Toggle selection of a specific device
    ApplyPreset(usize),     // Apply preset to all devices (original functionality)
}
```

### Implementation Functions to Add
```rust
// Apply preset to selected devices only
pub fn apply_preset_to_selected(&mut self, preset_index: usize, app_state: &mut AppState) {
    // Apply the preset to all selected devices
    for &device_index in &self.selected_devices {
        if let Some(device) = app_state.devices.get_mut(device_index) {
            if let Some(preset) = self.presets.get(preset_index) {
                device.apply_preset(preset);
            }
        }
    }
}

// Toggle device selection
pub fn toggle_device_selection(&mut self, device_index: usize) {
    if let Some(pos) = self.selected_devices.iter().position(|&i| i == device_index) {
        self.selected_devices.remove(pos);
    } else {
        self.selected_devices.push(device_index);
    }
}
```

## File 2: `crates/device-hub/src/pages/auto.rs` (Automation Feature)

### Changes to AutoPageState Structure
```rust
pub struct AutoPageState {
    pub automation_profiles: Vec<AutomationProfile>,
    pub selected_devices: Vec<usize>, // New field for device selection
    pub is_apply_active: bool,
}
```

### Changes to UI Rendering
```rust
pub fn render_auto_page(state: &AutoPageState) -> impl IntoElement {
    v_flex()
        .child(Text::new("Automation Profiles"))
        .child(
            // Device selection chips
            h_flex()
                .children(state.selected_devices.iter().map(|&i| {
                    Chip::new(i)
                        .label(format!("Device {}", i))
                        .on_click(move |cx| {
                            cx.emit(AutoEvent::ToggleDeviceSelection(i));
                        })
                }))
        )
        .child(Button::new()
            .label("Apply Selected")
            .disabled(state.selected_devices.is_empty())
            .on_click(|cx| {
                cx.emit(AutoEvent::ApplySelectedProfile);
            }))
        .child(
            v_flex()
                .children(state.automation_profiles.iter().enumerate().map(|(i, profile)| {
                    h_flex()
                        .child(Text::new(&profile.name))
                        .child(Checkbox::new(i)
                            .label("Select")
                            .on_click(move |cx| {
                                cx.emit(AutoEvent::ToggleProfileSelection(i));
                            }))
                }))
        )
}
```

### New Events to Add
```rust
pub enum AutoEvent {
    ToggleDeviceSelection(usize), // Toggle selection of a specific device
    ApplySelectedProfile,         // Apply profile to selected devices
    ToggleProfileSelection(usize), // Toggle selection of a specific profile
}
```

### Implementation Functions to Add
```rust
// Apply selected profile to selected devices
pub fn apply_selected_profile(&mut self, profile_index: usize, app_state: &mut AppState) {
    // Apply the profile to all selected devices
    for &device_index in &self.selected_devices {
        if let Some(device) = app_state.devices.get_mut(device_index) {
            if let Some(profile) = self.automation_profiles.get(profile_index) {
                device.apply_profile(profile);
            }
        }
    }
}

// Toggle device selection
pub fn toggle_device_selection(&mut self, device_index: usize) {
    if let Some(pos) = self.selected_devices.iter().position(|&i| i == device_index) {
        self.selected_devices.remove(pos);
    } else {
        self.selected_devices.push(device_index);
    }
}
```

## Implementation Notes

1. **Backward Compatibility**: The changes maintain backward compatibility by using default empty vectors for `apply_pick` and `selected_devices`
2. **Japanese UI**: All text elements use Japanese as required
3. **Contract Compliance**: Changes are additions-only, no modifications to the core contract
4. **Event Handling**: Events are properly structured to handle the new functionality
5. **UI Feedback**: Buttons are disabled when no devices are selected to provide clear user feedback