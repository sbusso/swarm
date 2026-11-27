//! Lists the cameras there are, opens one as a call would (`Camera::open`:
//! `SWARM_CAMERA`, then Settings' choice, then the first that starts),
//! takes a few pictures and prints what came, then stops it.
//!
//! cargo run -p swarm-app --example camera_check [-- pictures]
//! SWARM_CAMERA=test cargo run -p swarm-app --example camera_check

use std::time::{Duration, Instant};
use swarm_app::camera::{found, Camera};

fn main() -> anyhow::Result<()> {
    let wanted: u64 = std::env::args().nth(1).map_or(Ok(5), |a| a.parse())?;
    let cameras = found();
    println!("{} camera(s) found", cameras.len());
    for (i, camera) in cameras.iter().enumerate() {
        println!("  {i}: {}", camera.name);
    }

    let camera = Camera::open()?;
    let info = camera.info();
    println!("opened {} ({}): {}x{} {}, asked for {:?}", info.name, info.device, info.width, info.height, info.format, camera.asked());
    let mut pictures = camera.subscribe();
    let started = Instant::now();
    while camera.frames_captured() < wanted {
        if started.elapsed() > Duration::from_secs(10) || camera.ended() {
            anyhow::bail!("only {} picture(s) in {:?}", camera.frames_captured(), started.elapsed());
        }
        std::thread::sleep(Duration::from_millis(10));
        if pictures.has_changed().unwrap_or(false) {
            if let Some(picture) = pictures.borrow_and_update().clone() {
                let centre = picture.pixel(picture.width / 2, picture.height / 2);
                println!("picture {}: {}x{} {:?}, {} bytes, centre RGB {centre:?}", camera.frames_captured(), picture.width, picture.height, picture.format, picture.data.len());
            }
        }
    }
    println!("{wanted} pictures in {:?}; {}", started.elapsed(), camera.pace(Duration::from_secs(2)));
    let stopping = Instant::now();
    drop(camera);
    println!("stopped in {:?}", stopping.elapsed());
    Ok(())
}
