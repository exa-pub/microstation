//! The boards of a shared image, one id a line: `cargo run --example image -- s3-compact`.
fn main() -> Result<(), String> {
    let name = std::env::args().nth(1).ok_or("an image's name (s3-compact)")?;
    let all = boarddesc::all(std::path::Path::new("../../boards"))?;
    for b in boarddesc::image::Image::parse(&name)?.boards(&all) {
        println!("{}", b.station.id);
    }
    Ok(())
}
