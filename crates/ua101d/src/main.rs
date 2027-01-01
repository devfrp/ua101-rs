//! `ua101d`: user-space driver daemon for the Roland/EDIROL UA-101.
//!
//! It plays the role of Roland's Windows kernel driver (RDWM1049.SYS):
//! it owns the unit, runs the isochronous audio streams, mirrors the
//! internal mixer state and offers a control channel to the panel. On
//! Linux audio reaches applications through the `snd-aloop` loopback card;
//! on Windows through WASAPI loopback of a render endpoint.

#[cfg(target_os = "linux")]
mod alsa;
#[cfg(any(target_os = "linux", target_os = "windows"))]
mod bridge;
#[cfg(any(target_os = "linux", target_os = "windows"))]
mod control;
#[cfg(any(target_os = "linux", target_os = "windows"))]
mod daemon;
#[cfg(any(target_os = "linux", target_os = "windows"))]
mod pcm;
#[cfg(target_os = "linux")]
mod rtkit;
#[cfg(target_os = "windows")]
mod wasapi;

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    {
        daemon::run()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        anyhow::bail!("ua101d supports Linux and Windows only")
    }
}
