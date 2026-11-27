mod app;
mod cli;
mod live;

fn main() {
    bs_tui_common::term::main(cli::run);
}
