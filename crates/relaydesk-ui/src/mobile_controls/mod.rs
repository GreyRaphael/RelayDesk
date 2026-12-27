//! Android RustDesk-style Mouse Mode gesture engine, 2-state live IME controller
//! (Input Active vs Input Inactive), floating virtual mouse wheel/buttons,
//! top shortcut key bar, bottom action bar, and Mouse Mode gesture guide.

mod gestures;
mod ime;
mod touch_router;
mod views;

pub use gestures::{MobileGestureAction, MobileMouseGestureState, TouchSample};
pub use ime::{IME_CENTER, IME_GRID, LiveImeAction, LiveImeResult, MobileLiveImeState};
pub use touch_router::{
    MobileTouchEffects, MobileTouchRouter, MobileTouchUiState, MobileWidgetKind,
    apply_mobile_gesture_actions,
};
pub use views::{
    activate_mobile_input, clear_mobile_overlays_on_disconnect, close_files_drawer,
    deactivate_mobile_input, mobile_bottom_bar, mobile_floating_expand_button,
    mobile_floating_virtual_mouse, mobile_gesture_help_sheet, mobile_more_sheet,
    mobile_shortcut_and_ime_bar, reset_mobile_input_state,
};
