#![cfg(debug_assertions)]

use hestia_app::AppWindow;
use i_slint_backend_testing::ElementHandle;
use slint::{ComponentHandle, LogicalPosition, LogicalSize};

#[test]
fn direct_video_input_matches_the_centered_picture() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_is_android(true);
    ui.set_starting(false);
    ui.set_screen(4);
    ui.set_stream_direct_video(true);
    ui.set_stream_source_width(2560);
    ui.set_stream_source_height(1600);
    ui.window().set_size(LogicalSize::new(1280.0, 720.0));
    ui.show().unwrap();

    for (scale, width, height, x, y) in [
        (0, 1152.0, 720.0, 64.0, 0.0),
        (1, 1280.0, 800.0, 0.0, -40.0),
        (2, 1280.0, 720.0, 0.0, 0.0),
    ] {
        ui.set_stream_video_scale(scale);
        slint::platform::update_timers_and_animations();
        let picture = ElementHandle::find_by_element_id(&ui, "StreamView::video")
            .next()
            .unwrap();
        assert_eq!(picture.size(), LogicalSize::new(width, height));
        assert_eq!(picture.absolute_position(), LogicalPosition::new(x, y));
    }
}
