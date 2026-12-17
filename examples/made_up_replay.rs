use std::path::PathBuf;

use anyhow::{Context, Result};
use made_up::{FramesMade, made_up_replay};

#[path = "../tests/made_up/mod.rs"]
mod made_up;

fn main() -> Result<()> {
    let path: PathBuf = std::env::args_os()
        .nth(1)
        .context("usage: made_up_replay FILE")?
        .into();
    let (
        file,
        FramesMade {
            frames,
            snappy,
            by_our_compressor,
            by_the_snap_crate,
            unusual,
            broken,
        },
    ) = made_up_replay();
    std::fs::write(&path, &file).with_context(|| format!("writing {}", path.display()))?;
    eprintln!(
        "{}: {} bytes, {frames} frames, {snappy} snappy: {by_our_compressor} from our compressor, \
         {by_the_snap_crate} from the snap crate, {unusual} unusual, {broken} broken",
        path.display(),
        file.len()
    );
    Ok(())
}
