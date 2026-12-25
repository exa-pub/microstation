//! What an image is for: `cargo run --example image -- s3-compact` prints its boards, one id a
//! line. With `build`, for the firmware's scripts, of an image or of a board (then its image, for
//! this board alone):
//!
//! ```text
//! s3-compact esp32s3 sticks3       the image, its chip, the board (`-`: the image was named)
//! 8 partitions-8mb-v2.csv          each flash size, its partition table
//! ```
//!
//! With `without-id`: its boards whose stations have no id on the flash.
use boarddesc::image::Image;

fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let name = args.next().ok_or("an image's name (s3-compact) or a board's id")?;
    let what = args.next().unwrap_or_default();
    let all = boarddesc::all(std::path::Path::new("../../boards"))?;
    let board = all.iter().map(|(_, b)| b).find(|b| b.station.id == name);
    let image_name = board.map_or(Ok(name.clone()), Image::of)?;
    let image = Image::parse(&image_name)?;
    let boards = board.map_or_else(|| image.boards(&all), |b| vec![b]);
    match what.as_str() {
        "build" => {
            println!("{image_name} {} {}", image.soc, board.map_or("-", |b| &b.station.id));
            let mut sizes: Vec<u32> = boards.iter().map(|b| b.chip.flash_mb).collect();
            sizes.sort_unstable();
            sizes.dedup();
            for mb in sizes {
                println!("{mb} {}", image.table(mb));
            }
        }
        _ => {
            for b in boards.iter().filter(|b| what != "without-id" || b.station.without_id) {
                println!("{}", b.station.id);
            }
        }
    }
    Ok(())
}
