use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [arg] if arg == "--version" || arg == "-V" => {
            println!("kodama {}", kodama::VERSION);
            ExitCode::SUCCESS
        }
        [] => {
            println!("Kodama is an early prototype. Use --version to print its version.");
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("Usage: kodama [--version]");
            ExitCode::FAILURE
        }
    }
}
