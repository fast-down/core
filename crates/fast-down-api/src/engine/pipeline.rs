//! Builds the pull/push pipeline for a `.part` file.

use super::open_existing;
use crate::engine::shutdown::CtlShutdown;
use crate::{Config, Event, Tx, WriteMethod, utils::build_download_header};
use fast_down::{
    BoxPusher, CacheFilePusher, MmapFilePusher, UrlInfo,
    fast_puller::{CookieStore, FastDownPuller, FastDownPullerOptions},
};
use file_alloc::FileAlloc;
use std::path::Path;

/// Construct the (puller, pusher) pipeline for `path`.
///
/// Returns `None` if `shutdown` is triggered before construction finishes, and
/// `Some(Err(event))` (with the failure as a public [`Event`], for the caller to
/// report) if the HTTP client or the output file cannot be created.
///
/// * `config` drives the puller (headers, proxy, cert handling, local bind
///   address, redirect limit) and the writer choice.
/// * `info` supplies the file identity used for range validation and selects
///   the writer: on 64-bit targets a resumable `info.fast_download` download
///   with [`WriteMethod::Mmap`] uses [`MmapFilePusher`]; otherwise
///   [`CacheFilePusher`] (buffered + out-of-order reordering) is built with
///   `config.write_buffer_size` and the cache watermarks — including when
///   `write_method` is configured as `Mmap` but falls back to `Std` here
///   (non-ranged or unknown-size download, or a 32-bit target).
/// * `requested_url` is the URL the caller resolved. The request itself goes to
///   `info.final_url` (the redirect target), so credentials in `config.headers`
///   (`Authorization`, `Cookie`, `Host`, sensitive custom headers) are dropped
///   when the two are on different origins — the prefetch already strips them
///   across an origin boundary, and rebuilding the client on the target must not
///   put them back. The puller is also built with `requested_url` as its
///   credential origin, so its redirect chain applies the same rule on any
///   further hop as a second line of defense.
/// * `path` is the `.part` file to write; `tx` receives error events.
/// * `pre_reported_invalid` names the headers the prefetch already reported as
///   [`Event::InvalidHeader`] from its probe configuration (the caller's layer,
///   plus the recorded layer when a pinned `.fd` was merged for the probe), so
///   the merged config below does not report the same rejected header twice.
///
/// The prefetched response is **not** stored in the puller: the caller passes it
/// to the download entry point, which hands it to the one pull that starts at
/// byte 0.
///
/// With [`Config::pre_alloc`] enabled and a known size, the whole file is
/// reserved on disk right after it is opened ([`Event::Allocating`]); a failed
/// reservation is reported as [`Event::AllocError`] and does not abort.
#[allow(clippy::too_many_arguments)]
pub async fn build_pipeline(
    config: &Config,
    info: &UrlInfo,
    requested_url: &url::Url,
    path: &Path,
    tx: &Tx,
    shutdown: &CtlShutdown,
    cookie_store: CookieStore,
    pre_reported_invalid: &[String],
) -> Option<Result<(FastDownPuller, BoxPusher), Event>> {
    shutdown
        .run_until_cancelled(async move {
            // Report rejected headers here: this map is built from the run's
            // merged config, so it covers every header the download request
            // would carry (the prefetch probe only sees the caller's layer).
            // Names the prefetch already reported from that caller layer are
            // skipped, so one rejected header produces one event per run.
            let (headers, invalid) =
                build_download_header(&config.headers, requested_url, &info.final_url);
            for name in invalid {
                if !pre_reported_invalid.iter().any(|seen| seen == &name) {
                    let _ = tx.send(Event::InvalidHeader(name));
                }
            }
            let puller = FastDownPuller::new_with_credential_origin(
                FastDownPullerOptions {
                    url: info.final_url.clone(),
                    headers: headers.into(),
                    proxy: config.proxy.as_deref(),
                    accept_invalid_certs: config.accept_invalid_certs,
                    accept_invalid_hostnames: config.accept_invalid_hostnames,
                    cookie_store,
                    file_id: info.file_id.clone(),
                    available_ips: config.local_address.clone().into(),
                    max_redirects: config.max_redirects,
                    connect_timeout: config.connect_timeout,
                },
                requested_url,
            )
            .map_err(Event::BuildClientError)?;

            file_alloc::init_fast_alloc();
            let mut file = open_existing()
                .open(path)
                .await
                .map_err(Event::BuildPusherError)?;
            if info.size > 0 {
                let _ = tx.send(Event::Allocating(info.size));
                if config.pre_alloc {
                    match file.allocate(info.size).await {
                        Ok(()) => {
                            let _ = tx.send(Event::Allocated(info.size));
                        }
                        Err(e) => {
                            let _ = tx.send(Event::AllocError(e));
                        }
                    }
                } else {
                    match file.try_allocate(info.size).await {
                        Ok(true) => {
                            let _ = tx.send(Event::Allocated(info.size));
                        }
                        Ok(false) => {
                            // The platform offered no fast-reservation path, so
                            // nothing was reserved. Reporting success here would
                            // lie; the download grows the file on demand.
                        }
                        Err(e) => {
                            let _ = tx.send(Event::AllocError(e));
                        }
                    }
                }
            }
            let use_mmap = cfg!(target_pointer_width = "64")
                && info.fast_download
                && config.write_method == WriteMethod::Mmap;
            let pusher = if use_mmap {
                MmapFilePusher::new(file, info.size, config.sync_all)
                    .await
                    .map(BoxPusher::new)
            } else {
                CacheFilePusher::new(
                    file,
                    info.size,
                    config.sync_all,
                    config.cache_high_watermark,
                    config.cache_low_watermark,
                    config.write_buffer_size,
                )
                .await
                .map(BoxPusher::new)
            }
            .map_err(Event::BuildPusherError)?;
            let _ = tx.send(Event::WriteMethodChosen(if use_mmap {
                WriteMethod::Mmap
            } else {
                WriteMethod::Std
            }));
            Ok::<_, Event>((puller, pusher))
        })
        .await
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::create_channel;

    #[tokio::test]
    async fn a_configured_mmap_fallback_validates_the_std_tuning() {
        // `info.fast_download == false` forces the buffered Std pusher even though
        // `write_method` is Mmap, so the Std-only knobs are validated and used.
        let dir =
            std::env::temp_dir().join(format!("fd_pipeline_mmap_fallback_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("out.part");
        tokio::fs::write(&path, b"").await.unwrap();

        let url = url::Url::parse("https://example.com/file.bin").unwrap();
        let info = UrlInfo {
            size: 16,
            raw_name: "file.bin".to_string(),
            range_probe: fast_down::RangeProbe::Unsupported,
            fast_download: false,
            final_url: url.clone(),
            file_id: fast_down::FileId::default(),
            content_type: None,
        };
        let config = Config {
            write_method: WriteMethod::Mmap,
            write_buffer_size: 0,
            ..Config::default()
        };
        let (tx, _rx) = create_channel();
        let shutdown = CtlShutdown::new();
        let built = build_pipeline(
            &config,
            &info,
            &url,
            &path,
            &tx,
            &shutdown,
            CookieStore::default(),
            &[],
        )
        .await;
        let Some(Err(event)) = built else {
            panic!("a zero write buffer must fail the fallback Std build");
        };
        assert!(
            matches!(event, Event::BuildPusherError(_)),
            "expected BuildPusherError, got {event:?}"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A header the prefetch already reported from the caller's layer must not
    /// be reported a second time when the pipeline sees the merged config; a
    /// header only the merged layer carries is still reported once.
    #[tokio::test]
    async fn invalid_headers_already_reported_by_prefetch_are_not_repeated() {
        let dir =
            std::env::temp_dir().join(format!("fd_pipeline_invalid_header_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("out.part");
        tokio::fs::write(&path, b"").await.unwrap();

        let url = url::Url::parse("https://example.com/file.bin").unwrap();
        let info = UrlInfo {
            size: 16,
            raw_name: "file.bin".to_string(),
            range_probe: fast_down::RangeProbe::Unsupported,
            fast_download: false,
            final_url: url.clone(),
            file_id: fast_down::FileId::default(),
            content_type: None,
        };
        let mut headers = std::collections::HashMap::new();
        headers.insert("Invalid Name".to_string(), "x".to_string());
        headers.insert("Another Bad Name".to_string(), "y".to_string());
        let config = Config {
            headers: headers.into(),
            ..Config::default()
        };

        // Prefetch reported "Invalid Name" from the caller's layer; the
        // pipeline sees both names in the merged config and must only report
        // the one not reported yet.
        let (tx, rx) = create_channel();
        let shutdown = CtlShutdown::new();
        let built = build_pipeline(
            &config,
            &info,
            &url,
            &path,
            &tx,
            &shutdown,
            CookieStore::default(),
            &["Invalid Name".to_string()],
        )
        .await;
        assert!(
            matches!(built, Some(Ok(_))),
            "the pipeline must still build despite invalid headers"
        );
        drop(tx);
        let mut reported = Vec::new();
        while let Ok(event) = rx.recv().await {
            if let Event::InvalidHeader(name) = event {
                reported.push(name);
            }
        }
        assert_eq!(
            reported,
            ["Another Bad Name"],
            "only the header not already reported by the prefetch is emitted"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// `Proxy-Authorization` from the merged configuration is reported once as
    /// `InvalidHeader` and omitted, so the pipeline builds instead of failing
    /// with `BuildClientError::UnsupportedHeader`.
    #[tokio::test]
    async fn proxy_authorization_is_reported_and_pipeline_still_builds() {
        let dir =
            std::env::temp_dir().join(format!("fd_pipeline_proxy_auth_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("out.part");
        tokio::fs::write(&path, b"").await.unwrap();

        let url = url::Url::parse("https://example.com/file.bin").unwrap();
        let info = UrlInfo {
            size: 16,
            raw_name: "file.bin".to_string(),
            range_probe: fast_down::RangeProbe::Unsupported,
            fast_download: false,
            final_url: url.clone(),
            file_id: fast_down::FileId::default(),
            content_type: None,
        };
        let headers = std::collections::HashMap::from([(
            "Proxy-Authorization".to_string(),
            "Basic proxy-secret".to_string(),
        )]);
        let config = Config {
            headers: headers.into(),
            ..Config::default()
        };
        let (tx, rx) = create_channel();
        let shutdown = CtlShutdown::new();
        let built = build_pipeline(
            &config,
            &info,
            &url,
            &path,
            &tx,
            &shutdown,
            CookieStore::default(),
            &[],
        )
        .await;
        assert!(
            matches!(built, Some(Ok(_))),
            "an unsupported header must be reported, not fail the pipeline build"
        );
        drop(tx);
        let mut reported = Vec::new();
        while let Ok(event) = rx.recv().await {
            if let Event::InvalidHeader(name) = event {
                reported.push(name);
            }
        }
        assert_eq!(reported, ["Proxy-Authorization"]);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
