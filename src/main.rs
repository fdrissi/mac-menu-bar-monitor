//! Mac Monitor: a menu bar panel for CPU, memory and disk, and what is using them.

mod app;
mod draw;
mod events;
mod panel;
mod procs;
mod scan;
mod state;
mod sys;

fn main() {
    #[cfg(debug_assertions)]
    {
        let args: Vec<String> = std::env::args().skip(1).collect();
        match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
            ["--snapshot", dir] => return app::snapshot(dir),
            ["--selftest"] => return app::selftest(),
            ["--bench"] => return app::bench(),
            _ => {}
        }
    }
    app::run();
}
