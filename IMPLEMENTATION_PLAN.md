# Device Hub - Implementation Plan

## Project Overview
This document outlines the implementation of two features for the device-hub project as described in AGENTS.md:
1. Add an "上書き" (overwrite) button to PC presets for selective profile application
2. Implement a selective profile apply feature for automation profiles

## Feature 1: Add "上書き" button to PC presets

### Problem Statement
Currently, PC presets apply a selected preset to all connected devices. Users need the ability to selectively apply presets to only specific devices rather than all devices.

### Solution Approach
Modify the presets system to support multi-device selection and add a "上書き" button that applies presets only to selected devices.

### Key Changes Required in `crates/device-hub/src/pages/system.rs`

#### State Structure Modification
```rust
pub struct SystemPageState {
    pub presets: Vec<Preset>,
    pub apply_pick: Vec<usize>, // Changed from usize to Vec<usize>
    pub selected_devices: Vec<usize>, // New field to track device selection
    pub is_apply_active: bool,
}
```

#### Implementation Functions
- Change `apply_pick` from `usize` to `Vec<usize>` to support multiple device selection
- Add `selected_devices` field to track which devices are selected
- Add `apply_preset_to_selected()` function to apply presets only to selected devices
- Add `toggle_device_selection()` function to handle device selection toggling

#### UI Changes
- Add "上書き" button that applies presets only to selected devices
- Add device selection checkboxes for each device
- Disable "上書き" button when no devices are selected

### Events to Add
```rust
pub enum SystemEvent {
    ApplyPresetToSelected,  // Apply preset to selected devices
    ToggleDeviceSelection(usize), // Toggle selection of a specific device
    ApplyPreset(usize),     // Apply preset to all devices (original functionality)
}
```

## Feature 2: Selective profile apply for automation profiles

### Problem Statement
Automation profiles currently apply to all devices. Users need the ability to selectively apply automation profiles to only specific devices.

### Solution Approach
Add multi-device selection capability to the automation profiles system.

### Key Changes Required in `crates/device-hub/src/pages/auto.rs`

#### State Structure Modification
```rust
pub struct AutoPageState {
    pub automation_profiles: Vec<AutomationProfile>,
    pub selected_devices: Vec<usize>, // New field for device selection
    pub is_apply_active: bool,
}
```

#### UI Changes
- Add device selection chips for visual device selection
- Add "Apply Selected" button that applies profiles only to selected devices
- Add profile selection checkboxes for each automation profile

### Events to Add
```rust
pub enum AutoEvent {
    ToggleDeviceSelection(usize), // Toggle selection of a specific device
    ApplySelectedProfile,         // Apply profile to selected devices
    ToggleProfileSelection(usize), // Toggle selection of a specific profile
}
```

#### Implementation Functions
- Add `apply_selected_profile()` function to apply profiles only to selected devices
- Add `toggle_device_selection()` function to handle device selection toggling

## Implementation Constraints

### Technical Requirements
- All UI text must stay in Japanese (as required by AGENTS.md)
- No changes to prefs file format or devhub-core contract unless strictly necessary
- Follow additions-only contract changes rule (no modifications to existing APIs)
- `cargo check` must pass for the workspace on Linux
- Run `cargo clippy -p device-hub` if feasible
- Revert `Cargo.lock` before committing
- Do NOT push changes

### Code Structure Compliance
- Maintain UI branching only on caps (not device names/VID/PID)
- Keep UI components declarative using `SettingSpec` and `ActionSpec`
- Preserve existing functionality and patterns
- Use existing GPUI framework and patterns

## Files to Modify

1. **`crates/device-hub/src/pages/system.rs`** - For presets overwrite functionality
2. **`crates/device-hub/src/pages/auto.rs`** - For automation selective apply functionality

## Testing Considerations

- Verify that existing preset functionality remains unchanged
- Test that multi-device selection works correctly
- Ensure "上書き" button is disabled when no devices are selected
- Validate that automation profile selection works properly
- Confirm that `cargo check` and `cargo clippy` pass
- Test backward compatibility with existing code

## Next Steps (Implementation)

1. Execute actual code changes in the specified files
2. Verify `cargo check` passes for the workspace
3. Run `cargo clippy -p device-hub`
4. Revert `Cargo.lock` if modified
5. Make one local commit with Japanese message summarizing both features
6. Do NOT push the changes