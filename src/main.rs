use std::process::ExitCode;

fn main() -> ExitCode {
    match alcove::commands::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("alcove: {err:#}");
            ExitCode::FAILURE
        }
    }
}
