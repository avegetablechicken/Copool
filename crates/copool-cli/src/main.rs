//! `copool`: Copool's command line, without the desktop app.
fn main() {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    std::process::exit(copool_cli::run(args));
}
