//! Captures the screen for a few seconds, as sharing it in a call does,
//! and says how long it took to start, and each new picture's size,
//! format and time since the one before.
//!
//! cargo run --release -p swarm-app --example screen_capture [seconds]
//!
//! A screen that stands still sends no new pictures: move the pointer.

fn main() -> anyhow::Result<()> {
    use std::time::{Duration, Instant};
    let seconds: u64 = std::env::args().nth(1).map(|s| s.parse()).transpose()?.unwrap_or(3);
    let started = Instant::now();
    let screen = swarm_app::screen::Screen::open()?;
    let info = screen.info();
    println!("{} opened in {:?}", info.name, started.elapsed());
    let mut pictures = screen.subscribe();
    let mut last = Instant::now();
    let until = last + Duration::from_secs(seconds);
    while Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
        if !pictures.has_changed().unwrap_or(false) {
            continue;
        }
        let Some(picture) = pictures.borrow_and_update().clone() else { continue };
        println!("{}×{} {:?}, {} bytes, {:?} since the last", picture.width, picture.height, picture.format, picture.data.len(), last.elapsed());
        last = Instant::now();
    }
    let (taken, failed) = screen.counts();
    println!("{taken} pictures taken, {failed} couldn't be");
    if let Some(why) = screen.ended() {
        println!("sharing ended: {why}");
    }
    Ok(())
}
