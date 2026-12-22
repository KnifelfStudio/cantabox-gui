/// 托盘进程不占 Dock。必须在事件循环启动之后调用（winit 在 didFinishLaunching 里会设回 Regular）。
#[cfg(target_os = "macos")]
pub fn set_accessory() {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
    if let Some(mtm) = MainThreadMarker::new() {
        NSApplication::sharedApplication(mtm)
            .setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    }
}

#[cfg(not(target_os = "macos"))]
pub fn set_accessory() {}
