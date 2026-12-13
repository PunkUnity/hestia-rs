# Hestia RS changes to android-activity (v0.6.1)

Vendored from the crates.io release, used through `[patch.crates-io]` in the
root Cargo.toml. The GameActivity sources are left out: Hestia RS uses the
native-activity backend only.

1. **Pre-IME key filter** (`lib.rs`: `set_pre_ime_key_filter`;
   `native_activity/mod.rs`: `InputIteratorInner::next`). A native activity
   first gets each key before the input method, but `pre_dispatch` passes it
   straight on to the input method, so the application only sees what the
   input method doesn't take. Keys the filter selects skip `pre_dispatch`:
   the application's handler sees them first, and those it leaves unhandled
   still go to the input method as usual. Hestia RS selects a hardware
   keyboard's keys while streaming, so the keyboard app can't hold back
   their letters to build words.
