use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(error) = the_clerk::run(&args) {
        eprintln!("The Clerk: {error:#}");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
