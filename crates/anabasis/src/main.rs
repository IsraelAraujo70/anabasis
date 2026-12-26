use std::process::ExitCode;

#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> ExitCode {
    anabasis::tla_check::remember_program();
    #[cfg(target_env = "musl")]
    everystate::memlimit::set_reclaim(everystate::memlimit::reclaim_mimalloc);
    ExitCode::from(anabasis::cli::run_from_env())
}
