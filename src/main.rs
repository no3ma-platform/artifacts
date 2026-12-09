use std::ffi::OsString;
use std::io::{self, Write};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args = match std::env::args_os()
        .skip(1)
        .map(OsString::into_string)
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(args) => args,
        Err(_) => {
            let _ = writeln!(io::stderr(), "artifacts: arguments must be valid UTF-8");
            return ExitCode::from(2);
        }
    };
    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(e) => {
            let _ = writeln!(
                io::stderr(),
                "artifacts: cannot read current directory: {e}"
            );
            return ExitCode::from(1);
        }
    };
    ExitCode::from(artifacts::cli::run(&args, &cwd))
}
