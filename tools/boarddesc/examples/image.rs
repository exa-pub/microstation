//! What a shared image is for: `cargo run --example image -- s3-compact` prints its boards, one id
//! a line; with `build` its chip and their flash sizes (`esp32s3 8 16`), for firmware/build.sh.
fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let name = args.next().ok_or("an image's name (s3-compact)")?;
    let all = boarddesc::all(std::path::Path::new("../../boards"))?;
    let image = boarddesc::image::Image::parse(&name)?;
    let boards = image.boards(&all);
    if args.next().as_deref() == Some("build") {
        let mut sizes: Vec<u32> = boards.iter().map(|b| b.chip.flash_mb).collect();
        sizes.sort_unstable();
        sizes.dedup();
        let sizes: Vec<String> = sizes.iter().map(u32::to_string).collect();
        println!("{} {}", image.soc, sizes.join(" "));
    } else {
        for b in boards {
            println!("{}", b.station.id);
        }
    }
    Ok(())
}
