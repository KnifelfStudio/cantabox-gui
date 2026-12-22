slint::include_modules!();

mod config;
mod engine;
mod harden;
mod ipc;
mod kernel;
mod macos;
mod relay;
mod service;
mod store;
mod subscription;
mod sysproxy;
mod tray;
mod ui;

#[derive(Debug)]
enum Mode {
    Tray,
    Ui,
}

fn parse_mode(args: &[String]) -> Result<Mode, String> {
    match args {
        [] => Ok(Mode::Tray),
        [a] if a == "ui" => Ok(Mode::Ui),
        _ => Err(format!("未知参数: {}", args.join(" "))),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match parse_mode(&args) {
        Ok(Mode::Tray) => tray::run().map_err(|e| e.to_string()),
        Ok(Mode::Ui) => ui::run().map_err(|e| e.to_string()),
        Err(e) => Err(e),
    };
    if let Err(e) = r {
        eprintln!("cantabox-gui: {e}");
        std::process::exit(2);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn parse_mode_cases() {
        assert!(matches!(super::parse_mode(&[]), Ok(super::Mode::Tray)));
        assert!(matches!(
            super::parse_mode(&["ui".into()]),
            Ok(super::Mode::Ui)
        ));
        assert!(
            super::parse_mode(&["service".into()])
                .unwrap_err()
                .contains("service")
        );
    }
}
