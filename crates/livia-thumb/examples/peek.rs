//! What the shell would show, without the shell: `cargo run -p livia-thumb
//! --example peek -- <file.lvb>` prints how long the lookup took and what came
//! out of it. The point of the timing is that it stays flat as the container
//! grows -- the handler reads a few records, never the file.

fn main() {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: peek <file.lvb>");
        std::process::exit(2);
    };
    let mut file = std::fs::File::open(&path).expect("open the container");
    let started = std::time::Instant::now();
    let picture = livia_thumb::cover_picture(&mut file).expect("read a thumbnail");
    let elapsed = started.elapsed();
    println!(
        "{path}: {}x{}, in {:.1}ms",
        picture.width(),
        picture.height(),
        elapsed.as_secs_f64() * 1000.0
    );
}
