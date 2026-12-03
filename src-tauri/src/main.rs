fn main() {
    env_logger::init();

    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "gDrive-Backup {}\n\nUSAGE:\n  gdrive-backup               open the desktop window\n  gdrive-backup run --once    run one incremental backup, head-less\n  gdrive-backup --version     print the version\n\nConfiguration: {}\nDirection: Google Drive (source) -> local folder (destination), one way.\nGoogle Drive access: read-only (scope drive.readonly). Nothing is ever written to Drive.",
            env!("CARGO_PKG_VERSION"),
            gdrive_core::Config::default_path().display()
        );
        return;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("gdrive-backup {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if args.len() > 1 && args[1] == "run" {
        if !args.iter().any(|a| a == "--once") {
            eprintln!("usage: gdrive-backup run --once");
            std::process::exit(2);
        }
        std::process::exit(gdrive_backup_lib::run_headless());
    }

    gdrive_backup_lib::run();
}
