# Device Hub - Implementation Summary

## Overview
This document describes the implementation of two features requested for the device-hub project:
1. Add an "上書き" (overwrite) button to PC presets for selective profile application
2. Implement a selective profile apply feature for automation profiles

## Feature 1: Add "上書き" button to PC presets

### Problem
Currently, the PC presets functionality applies a selected preset to all devices. Users need the ability to selectively apply presets to only specific devices.

### Solution
Modify the presets system in `crates/device-hub/src/pages/system.rs` to:
- Change `apply_pick` field from `usize` to `Vec<usize>` to support multiple device selection
- Add UI elements for selecting specific devices
- Add an "上書き" (overwrite) button that applies the preset to only selected devices
- Maintain backward compatibility with existing functionality

### Key Changes
1. **State Structure**: Update `SystemPageState` to support multi-device selection
2. **UI Elements**: Add device selection checkboxes and "上書き" button
3. **Event Handling**: Add new events for device selection and selective application
4. **Functionality**: Implement logic to apply presets only to selected devices

### Implementation Details
- `apply_pick` field changed from `usize` to `Vec<usize>`
- Add `selected_devices` field to track which devices are selected
- Add "上書き" button that triggers `SystemEvent::ApplyPresetToSelected`
- Add `ToggleDeviceSelection` event to handle device selection
- UI includes checkboxes for each device and an "上書き" button

## Feature 2: Selective profile apply for automation profiles

### Problem
Automation profiles currently apply to all devices. Users need the ability to selectively apply automation profiles to only specific devices.

### Solution
Modify the automation system in `crates/device-hub/src/pages/auto.rs` to:
- Add multi-device selection capability
- Implement UI elements for selecting specific devices
- Add "Apply Selected" button for selective application
- Support multi-select chips for device selection

### Key Changes
1. **State Structure**: Update `AutoPageState` to support device selection
2. **UI Elements**: Add device selection chips and "Apply Selected" button
3. **Event Handling**: Add events for device and profile selection
4. **Functionality**: Implement logic to apply profiles only to selected devices

### Implementation Details
- Add `selected_devices` field to `AutoPageState`
- Add device selection chips for visual device selection
- Add "Apply Selected" button that triggers selective application
- Add `ToggleDeviceSelection` and `ToggleProfileSelection` events
- Implement `ApplySelectedProfile` event to apply to selected devices only

## Implementation Constraints

### Technical Requirements
- All UI text must stay in Japanese
- No changes to prefs file format or devhub-core contract unless strictly necessary
- Follow additions-only contract changes rule
- `cargo check` must pass for the workspace on Linux
- Run `cargo clippy -p device-hub` if feasible
- Revert `Cargo.lock` before committing

### Code Structure
- Maintain the existing UI branching rules based on caps only
- Keep UI components declarative using `SettingSpec` and `ActionSpec`
- Ensure changes don't break existing functionality
- Use the existing GPUI framework and patterns

## Files to Modify

1. **`crates/device-hub/src/pages/system.rs`** - For Feature 1 (presets overwrite)
2. **`crates/device-hub/src/pages/auto.rs`** - For Feature 2 (automation selective apply)

## Approach

The implementation will:
1. Modify the state structures in both files to support multi-device selection
2. Update the UI to include selection controls and the new "上書き" button
3. Add appropriate event handling for device selection and application
4. Implement the core logic to apply presets/profiles only to selected devices
5. Ensure backward compatibility with existing functionality

## Testing Considerations

- Verify that existing preset functionality remains unchanged
- Test that multi-device selection works correctly
- Ensure "上書き" button is disabled when no devices are selected
- Validate that automation profile selection works properly
- Confirm that `cargo check` and `cargo clippy` pass

This implementation will provide users with the ability to selectively apply presets and automation profiles, making the device hub more flexible and user-friendly while maintaining all existing functionality.