//! Minimal example: resume an interrupted download.
//!
//! Runs a download, cancels it part-way, inspects the on-disk `.fd` state, then
//! resumes it from where it stopped.
//!
//! Run: cargo run -p fast-down-api --example plan_resume

#![allow(clippy::pedantic)]

use fast_down_api::{Ctx, Event, PartialConfig, StartMode, State, create_channel};
use url::Url;

const URL: &str = "http://speedtest.tele2.net/10MB.zip";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out = std::env::temp_dir().join("fd_plan_resume");
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(&out)?;

    let config = PartialConfig {
        save_dir: Some(out.clone()),
        filename: Some("file.bin".into()),
        parse_filename: Some(false),
        threads: Some(8),
        ..Default::default()
    };
    let url = Url::parse(URL)?;

    // 1. Start a download and cancel it once 30% has landed, leaving a
    //    `.part`/`.fd` pair behind.
    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(url.clone(), config.clone()).build(&tx).await?;
    // A fresh download into an emptied directory finds no pair, so `build` leaves
    // `fd_path` unset and the default `<final>.fd` is predictable here (`save_dir`
    // and `filename` are fixed above). A build that does find a `.fd` or a lone
    // `.part` returns that location, which is always the one to use.
    let mut fd_name = ready.final_path.clone().into_os_string();
    fd_name.push(".fd");
    let fd_path = std::path::PathBuf::from(fd_name);

    let handle = ready.start(StartMode::Auto, tx, &ctx);
    let mut cancelled = false;
    // Drain events; cancel once enough has landed. `start` already runs the
    // download in the background, so this is the foreground work.
    while let Ok(ev) = rx.recv().await {
        match ev {
            Event::Progress(pr) if pr.push.percent > 30.0 => {
                handle.abort();
                cancelled = true;
                break;
            }
            // A fast link can finish before the first progress frame crosses 30%:
            // the `.fd` is gone and the `.part` has been renamed, so there is
            // nothing left to resume. Say so instead of downloading the file
            // again in the "resume" step below.
            Event::Terminated(_) => break,
            _ => {}
        }
    }
    // Let the run finish unwinding after cancellation.
    let reason = handle.await;
    println!("interrupted at 30%: {cancelled}");
    if !cancelled {
        println!("the download already ended ({reason:?}); nothing was left to resume");
        return Ok(());
    }

    // 2. Inspect the persisted state without touching the network. `Record::load`
    //    decodes the `.fd`; `Record` is the file's in-memory form.
    if let Ok(record) = fast_down_api::Record::load(&fd_path).await {
        println!(
            "on disk: {} byte-ranges, {} bytes fetched",
            record.progress().len(),
            record.downloaded()
        );
    }

    // 3. Resume: pin the `.fd`, then start in `Resume` mode. `build` reads the
    //    state and re-checks the remote identity and the `.part`, so a changed
    //    remote is caught here rather than corrupting the output.
    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::at_path(url.clone(), fd_path.clone(), config.clone())
        .build(&tx)
        .await?;
    println!("resuming: {:?}", ready.outcome);

    let handle = ready.start(StartMode::Resume, tx, &ctx);

    // Drain until the terminal event, then take the outcome from the handle.
    while let Ok(ev) = rx.recv().await {
        match ev {
            Event::Resumed { progress, .. } => {
                let got: u64 = progress.iter().map(|r| r.end - r.start).sum();
                println!("resuming from {got} bytes");
            }
            Event::Progress(pr) => println!("{:5.1}%  {} B/s", pr.push.percent, pr.push.bps),
            Event::Renamed(path) => println!("renamed -> {}", path.display()),
            Event::Terminated(_) => break,
            other => println!("{other:?}"),
        }
    }
    println!("ended: {:?}", handle.await);

    Ok(())
}
