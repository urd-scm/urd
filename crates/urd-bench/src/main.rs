//! The `urd-bench` program: reads its command line, runs the bench, and prints the report.

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let options = match urd_bench::parse(&args) {
        Ok(options) => options,
        Err(failure) => {
            eprintln!("{failure}");
            return ExitCode::from(failure.exit_code());
        }
    };
    match urd_bench::run(&options) {
        Ok(report) if options.json => match report.json() {
            Ok(json) => {
                println!("{json}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("can't write the report: {error}");
                ExitCode::FAILURE
            }
        },
        Ok(report) => {
            print!("{}", report.table());
            ExitCode::SUCCESS
        }
        Err(failure) => {
            eprintln!("urd-bench: {failure}");
            ExitCode::from(failure.exit_code())
        }
    }
}
