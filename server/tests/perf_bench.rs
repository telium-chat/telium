//! Reproducible end-to-end HTTP performance benchmark suite for `telium-server`.
//!
//! Run with:
//!   cargo test --release --test perf_bench -- --ignored --nocapture --test-threads=1

use futures_util::StreamExt;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;
use telium_server::config::{Config, MediaDefault};

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct Server {
    base: String,
    client: reqwest::Client,
    dir: std::path::PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn start() -> Server {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("telium-perf-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let mut cfg = Config {
        server_name: "bench.example".into(),
        public_base_url: format!("http://{addr}"),
        database_url: format!("sqlite://{}/telium.db?mode=rwc", dir.display()),
        media_dir: dir.join("media"),
        ..Config::default()
    };
    cfg.backup.enabled = false;
    cfg.archive.dir = dir.join("cold");
    cfg.rate_limit.enabled = false;
    cfg.media_policy.default = MediaDefault::Enabled;
    cfg.media_policy.max_file_bytes = 64 * 1024 * 1024;
    cfg.media_policy.min_free_bytes = 1024 * 1024;

    let state = telium_server::build_state(cfg).await.unwrap();
    let app = telium_server::routes::router(state);
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });

    Server {
        base: format!("http://{addr}"),
        client: reqwest::Client::builder()
            .pool_max_idle_per_host(32)
            .build()
            .unwrap(),
        dir,
    }
}

async fn register_user(s: &Server, localpart: &str) -> String {
    let resp = s
        .client
        .post(format!("{}/_telium/v1/register", s.base))
        .json(&json!({ "localpart": localpart, "password": "correct horse battery" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let body: Value = resp.json().await.unwrap();
    body["access_token"].as_str().unwrap().to_string()
}

fn current_rss_kib() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest.split_whitespace().next()?.parse::<u64>().ok();
        }
    }
    None
}

fn peak_rss_kib() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            return rest.split_whitespace().next()?.parse::<u64>().ok();
        }
    }
    None
}

fn make_payload(size: usize, seed: u8) -> Vec<u8> {
    let mut buf = vec![0u8; size];
    // Fast deterministic non-repeating pattern so each upload has a distinct BLAKE3 hash.
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15 ^ (seed as u64);
    for chunk in buf.chunks_exact_mut(8) {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        chunk.copy_from_slice(&x.to_le_bytes());
    }
    buf
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn bench_all() {
    let s = start().await;
    let token = register_user(&s, "benchuser").await;

    // -------------------------------------------------------------------------
    // 1. Concurrent authenticated HomeAuth reads
    // -------------------------------------------------------------------------
    // Warm up connection pool & first last_seen write
    for _ in 0..8 {
        let r = s
            .client
            .get(format!("{}/_telium/v1/media/preference", s.base))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
    }

    let concurrency = 16usize;
    let per_worker = 100usize;
    let total_reqs = concurrency * per_worker;
    let url = format!("{}/_telium/v1/media/preference", s.base);

    let t0 = Instant::now();
    let mut handles = Vec::with_capacity(concurrency);
    for _ in 0..concurrency {
        let client = s.client.clone();
        let url = url.clone();
        let tok = token.clone();
        handles.push(tokio::spawn(async move {
            let mut lats_us = Vec::with_capacity(per_worker);
            for _ in 0..per_worker {
                let req_t0 = Instant::now();
                let resp = client.get(&url).bearer_auth(&tok).send().await.unwrap();
                assert_eq!(resp.status().as_u16(), 200);
                let _ = resp.bytes().await.unwrap();
                lats_us.push(req_t0.elapsed().as_micros() as u64);
            }
            lats_us
        }));
    }
    let mut all_lats = Vec::with_capacity(total_reqs);
    for h in handles {
        all_lats.extend(h.await.unwrap());
    }
    let elapsed_auth = t0.elapsed();
    all_lats.sort_unstable();
    let p50_ms = all_lats[all_lats.len() / 2] as f64 / 1000.0;
    let p95_ms = all_lats[(all_lats.len() * 95) / 100] as f64 / 1000.0;
    let rps = total_reqs as f64 / elapsed_auth.as_secs_f64();
    println!(
        "BENCH_HOME_AUTH_READS: total_reqs={} elapsed_ms={:.2} rps={:.1} p50_ms={:.3} p95_ms={:.3}",
        total_reqs,
        elapsed_auth.as_secs_f64() * 1000.0,
        rps,
        p50_ms,
        p95_ms
    );

    // -------------------------------------------------------------------------
    // 2. Large Media Uploads (10 x 16 MiB = 160 MiB unique files)
    // -------------------------------------------------------------------------
    let upload_size = 16 * 1024 * 1024;
    let upload_count = 10usize;
    let payloads: Vec<Vec<u8>> = (0..upload_count)
        .map(|i| make_payload(upload_size, i as u8 + 1))
        .collect();

    let t0 = Instant::now();
    for (i, payload) in payloads.into_iter().enumerate() {
        let resp = s
            .client
            .post(format!("{}/_telium/v1/media", s.base))
            .bearer_auth(&token)
            .header("Content-Type", "application/octet-stream")
            .header("X-Telium-Filename", format!("bench-{i}.bin"))
            .body(payload)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let _: Value = resp.json().await.unwrap();
    }
    let elapsed_up = t0.elapsed();
    let total_up_mib = (upload_size * upload_count) as f64 / (1024.0 * 1024.0);
    println!(
        "BENCH_MEDIA_UPLOADS: total_mib={:.1} elapsed_ms={:.2} mib_per_sec={:.1}",
        total_up_mib,
        elapsed_up.as_secs_f64() * 1000.0,
        total_up_mib / elapsed_up.as_secs_f64()
    );

    // -------------------------------------------------------------------------
    // 3. Concurrent Large Media Downloads (16 x 32 MiB = 512 MiB)
    // -------------------------------------------------------------------------
    let dl_size = 32 * 1024 * 1024;
    let big_payload = make_payload(dl_size, 99);
    let up_resp: Value = s
        .client
        .post(format!("{}/_telium/v1/media", s.base))
        .bearer_auth(&token)
        .header("Content-Type", "application/octet-stream")
        .header("X-Telium-Filename", "big-32m.bin")
        .body(big_payload)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let hash = up_resp["hash"].as_str().unwrap().to_string();
    let cap = up_resp["capability"].as_str().unwrap().to_string();
    let dl_url = format!("{}/_telium/v1/media/{hash}?cap={cap}", s.base);

    let rss_before = current_rss_kib().unwrap_or(0);
    let hwm_before = peak_rss_kib().unwrap_or(0);

    let dl_concurrency = 16usize;
    let t0 = Instant::now();
    let mut dl_handles = Vec::with_capacity(dl_concurrency);
    for _ in 0..dl_concurrency {
        let client = s.client.clone();
        let dl_url = dl_url.clone();
        dl_handles.push(tokio::spawn(async move {
            let req_t0 = Instant::now();
            let resp = client.get(&dl_url).send().await.unwrap();
            assert_eq!(resp.status().as_u16(), 200);
            let mut stream = resp.bytes_stream();
            let mut ttfb_us = None;
            let mut read_bytes = 0usize;
            while let Some(chunk) = stream.next().await {
                let c = chunk.unwrap();
                if ttfb_us.is_none() {
                    ttfb_us = Some(req_t0.elapsed().as_micros() as u64);
                }
                read_bytes += c.len();
            }
            assert_eq!(read_bytes, dl_size);
            ttfb_us.unwrap_or(0)
        }));
    }
    let mut ttfbs = Vec::with_capacity(dl_concurrency);
    for h in dl_handles {
        ttfbs.push(h.await.unwrap());
    }
    let elapsed_dl = t0.elapsed();
    let rss_after = current_rss_kib().unwrap_or(0);
    let hwm_after = peak_rss_kib().unwrap_or(0);
    let avg_ttfb_ms = (ttfbs.iter().sum::<u64>() as f64 / ttfbs.len() as f64) / 1000.0;
    let total_dl_mib = (dl_size * dl_concurrency) as f64 / (1024.0 * 1024.0);
    println!(
        "BENCH_MEDIA_DOWNLOADS: total_mib={:.1} elapsed_ms={:.2} mib_per_sec={:.1} avg_ttfb_ms={:.3} rss_before_mib={:.1} rss_after_mib={:.1} peak_hwm_delta_mib={:.1}",
        total_dl_mib,
        elapsed_dl.as_secs_f64() * 1000.0,
        total_dl_mib / elapsed_dl.as_secs_f64(),
        avg_ttfb_ms,
        rss_before as f64 / 1024.0,
        rss_after as f64 / 1024.0,
        hwm_after.saturating_sub(hwm_before) as f64 / 1024.0,
    );

    // -------------------------------------------------------------------------
    // 4. Concurrent Byte-Range Downloads (16 x 4 MiB = 64 MiB)
    // -------------------------------------------------------------------------
    let range_len = 4 * 1024 * 1024;
    let t0 = Instant::now();
    let mut rng_handles = Vec::with_capacity(dl_concurrency);
    for _ in 0..dl_concurrency {
        let client = s.client.clone();
        let dl_url = dl_url.clone();
        rng_handles.push(tokio::spawn(async move {
            let req_t0 = Instant::now();
            let resp = client
                .get(&dl_url)
                .header("Range", format!("bytes=0-{}", range_len - 1))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status().as_u16(), 206);
            let mut stream = resp.bytes_stream();
            let mut ttfb_us = None;
            let mut read_bytes = 0usize;
            while let Some(chunk) = stream.next().await {
                let c = chunk.unwrap();
                if ttfb_us.is_none() {
                    ttfb_us = Some(req_t0.elapsed().as_micros() as u64);
                }
                read_bytes += c.len();
            }
            assert_eq!(read_bytes, range_len);
            ttfb_us.unwrap_or(0)
        }));
    }
    let mut rng_ttfbs = Vec::with_capacity(dl_concurrency);
    for h in rng_handles {
        rng_ttfbs.push(h.await.unwrap());
    }
    let elapsed_rng = t0.elapsed();
    let avg_rng_ttfb_ms =
        (rng_ttfbs.iter().sum::<u64>() as f64 / rng_ttfbs.len() as f64) / 1000.0;
    let total_rng_mib = (range_len * dl_concurrency) as f64 / (1024.0 * 1024.0);
    println!(
        "BENCH_MEDIA_RANGE_DOWNLOADS: total_mib={:.1} elapsed_ms={:.2} mib_per_sec={:.1} avg_ttfb_ms={:.3}",
        total_rng_mib,
        elapsed_rng.as_secs_f64() * 1000.0,
        total_rng_mib / elapsed_rng.as_secs_f64(),
        avg_rng_ttfb_ms,
    );
}
