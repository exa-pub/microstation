//! Print a board's generated firmware module: `cargo run --example gen -- boards/<id>/board.toml`.
fn main() {
    let path = std::env::args().nth(1).expect("board.toml");
    match boarddesc::Board::load(std::path::Path::new(&path)).and_then(|b| b.firmware()) {
        Ok(text) => print!("{text}"),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}
