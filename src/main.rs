use std::process::ExitCode;

fn main() -> ExitCode {
    let code = gainmap_audit::cli::run_env();
    ExitCode::from(code as u8)
}
