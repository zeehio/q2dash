fn main() {
    if let Err(err) = dash_shiny::worker::run() {
        eprintln!("dash-shiny-worker: {err}");
        std::process::exit(1);
    }
}
