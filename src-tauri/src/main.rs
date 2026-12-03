#![cfg_attr(all(target_os = "windows", not(dev)), windows_subsystem = "windows")]

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = usagebar_lib::statusline_main(&args) {
        std::process::exit(code);
    }
    usagebar_lib::run();
}
