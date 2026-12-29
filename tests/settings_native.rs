pub use rift_wm::{actor, common, layout_engine, sys, ui};
#[allow(dead_code, unused_imports)]
#[path = "../src/ui/settings/mod.rs"]
mod settings;
fn main() {
    // Uses real AppKit controls in a hidden window, so it is ignored by default. Run it with `cargo test --test settings_native -- --ignored`
    // nextest discovers it via `--list`; report it only in the ignored listing so it is skipped by default.
    let args: Vec<String> = std::env::args().collect();
    let ignored = args.iter().any(|arg| arg == "--ignored" || arg == "--include-ignored");
    if args.iter().any(|arg| arg == "--list") {
        if args.iter().any(|arg| arg == "--ignored") {
            println!("settings_native: test");
        }
        return;
    }
    if !ignored {
        println!("settings_native: skipped (native AppKit checks); pass --ignored to run");
        return;
    }
    let mtm = objc2::MainThreadMarker::new().unwrap();
    let ui = cgs::ui::Ui::new(mtm);
    objc2_app_kit::NSApplication::sharedApplication(mtm).finishLaunching();
    if let Some(index) = args.iter().position(|arg| arg == "--render") {
        settings::native_tests::render(
            ui,
            args.iter().any(|arg| arg == "--dark"),
            args.iter().any(|arg| arg == "--small"),
            args.iter()
                .position(|arg| arg == "--scope")
                .map(|i| args[i + 1].parse().unwrap()),
            args.iter()
                .position(|arg| arg == "--page")
                .map(|i| args[i + 1].parse().unwrap()),
            args.iter().position(|arg| arg == "--size").map(|i| {
                let (width, height) = args[i + 1].split_once('x').expect("--size WIDTHxHEIGHT");
                cgs::ui::CGSize::new(width.parse().unwrap(), height.parse().unwrap())
            }),
            &args[index + 1],
        );
    } else if args.iter().any(|arg| arg == "--overview") {
        objc2::rc::autoreleasepool(|_| settings::native_tests::run_overview(ui));
        println!("Overview native shortcut editing and toolbar preference passed");
    } else if args.iter().any(|arg| arg == "--keyboard") {
        objc2::rc::autoreleasepool(|_| settings::native_tests::run_keyboard(ui));
        println!("Keyboard manager native controls, recording, conflicts and catalog passed");
    } else if args.iter().any(|arg| arg == "--animations") {
        settings::native_tests::run_animations(ui);
        println!("Animations page controls, preview transitions and teardown passed");
    } else if args.iter().any(|arg| arg == "--gestures") {
        settings::native_tests::run_gestures(ui);
        println!("Gestures page cards, editors, links, search and teardown passed");
    } else if args.iter().any(|arg| arg == "--about") {
        settings::native_tests::run_about(ui);
        settings::native_tests::run_update_settings(ui);
        println!("About update states and pending-request teardown passed");
    } else {
        objc2::rc::autoreleasepool(|_| settings::native_tests::run(ui));
        settings::native_tests::run_about(ui);
        println!("Settings native controls, About updates, synchronization and teardown passed");
    }
}
