use tauri::AppHandle;
use tauri_plugin_autostart::ManagerExt;

/// 开机启动读写接口，便于在测试中替换真实系统状态
pub(crate) trait LaunchAtLoginController {
    fn is_enabled(&self) -> Result<bool, String>;
    fn enable(&self) -> Result<(), String>;
    fn disable(&self) -> Result<(), String>;
}

struct PluginLaunchAtLogin<'a> {
    app: &'a AppHandle,
}

impl LaunchAtLoginController for PluginLaunchAtLogin<'_> {
    fn is_enabled(&self) -> Result<bool, String> {
        self.app
            .autolaunch()
            .is_enabled()
            .map_err(|error| error.to_string())
    }

    fn enable(&self) -> Result<(), String> {
        self.app
            .autolaunch()
            .enable()
            .map_err(|error| error.to_string())
    }

    fn disable(&self) -> Result<(), String> {
        self.app
            .autolaunch()
            .disable()
            .map_err(|error| error.to_string())
    }
}

/// 读取当前系统的开机启动状态，不依赖本地缓存开关
pub(crate) fn read_launch_at_login(app: &AppHandle) -> Result<bool, String> {
    PluginLaunchAtLogin { app }.is_enabled()
}

/// 按目标开关更新系统开机启动项，并回读真实状态
pub(crate) fn write_launch_at_login(app: &AppHandle, enabled: bool) -> Result<bool, String> {
    set_launch_at_login(&PluginLaunchAtLogin { app }, enabled)
}

/// 启用或关闭开机启动后再次读取系统状态，避免界面与系统设置不一致
pub(crate) fn set_launch_at_login(
    controller: &impl LaunchAtLoginController,
    enabled: bool,
) -> Result<bool, String> {
    if enabled {
        controller.enable()?;
    } else {
        controller.disable()?;
    }
    controller.is_enabled()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct FakeLaunchAtLogin {
        enabled: Cell<bool>,
        fail_next: Cell<bool>,
    }

    impl FakeLaunchAtLogin {
        fn new(enabled: bool) -> Self {
            Self {
                enabled: Cell::new(enabled),
                fail_next: Cell::new(false),
            }
        }
    }

    impl LaunchAtLoginController for FakeLaunchAtLogin {
        fn is_enabled(&self) -> Result<bool, String> {
            Ok(self.enabled.get())
        }

        fn enable(&self) -> Result<(), String> {
            if self.fail_next.replace(false) {
                return Err("enable failed".into());
            }
            self.enabled.set(true);
            Ok(())
        }

        fn disable(&self) -> Result<(), String> {
            if self.fail_next.replace(false) {
                return Err("disable failed".into());
            }
            self.enabled.set(false);
            Ok(())
        }
    }

    #[test]
    fn default_os_state_stays_off_until_enabled() {
        let controller = FakeLaunchAtLogin::new(false);
        assert!(!controller.is_enabled().unwrap());
    }

    #[test]
    fn enabling_and_disabling_returns_actual_os_state() {
        let controller = FakeLaunchAtLogin::new(false);

        assert!(set_launch_at_login(&controller, true).unwrap());
        assert!(controller.is_enabled().unwrap());

        assert!(!set_launch_at_login(&controller, false).unwrap());
        assert!(!controller.is_enabled().unwrap());
    }

    #[test]
    fn failed_toggle_does_not_claim_success() {
        let controller = FakeLaunchAtLogin::new(false);
        controller.fail_next.set(true);

        let error = set_launch_at_login(&controller, true).unwrap_err();
        assert_eq!(error, "enable failed");
        assert!(!controller.is_enabled().unwrap());
    }
}
