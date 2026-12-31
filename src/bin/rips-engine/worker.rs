//! Reserve worker HTTP server for distributed computation.

use std::process::ExitCode;
use std::sync::Arc;

use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path},
    http::{HeaderMap, StatusCode, header::CONTENT_TYPE},
    response::IntoResponse,
    routing::{get, post, put},
};
use insurance_core::alm::reserve_dispatch::{
    CONTENT_TYPE_BINARY, LocalDispatcher, MISSING_TABLE_SET_HEADER, PolicySnapshot,
    RESERVE_BATCH_PROTOCOL_VERSION, ReserveBatch, ReserveDispatcher, TableSet, TableSetCache,
    partition_policies, populate_synthetic_asset_context,
};

use crate::metrics::WorkerMetrics;

/// Maximum JSON request body accepted on `POST /reserve-batch` (64 MiB),
/// raised from Axum's 2 MiB default so whole-block aggregate GPVAD batches
/// (15k–50k+ policies plus assumption tables) never fail with HTTP 413.
pub(crate) const MAX_RESERVE_BATCH_BODY_BYTES: usize = 64 * 1024 * 1024;

pub(crate) fn resolve_worker_id(bind: &str, port: u16) -> String {
    for var in ["RIPS_WORKER_ID", "HOSTNAME", "COMPUTERNAME"] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return format!("{trimmed}:{port}");
            }
        }
    }
    format!("{bind}:{port}")
}

/// Execute the worker startup self-test, verifying deterministic + stochastic
/// local dispatch (`70 + 30 == 100` reserves with valid `AlAssetContext`), GPU
/// inner-loop detection, and throughput benchmark.
pub(crate) fn run_worker_self_test(worker_id: &str) -> anyhow::Result<usize> {
    eprintln!("=== Worker Self-Test ===\n");

    // Test 1: Reserve dispatcher basic functionality
    eprint!("1. Reserve dispatcher... ");
    let dispatcher = LocalDispatcher::with_worker_id(worker_id);
    let test_policies: Vec<PolicySnapshot> = (0..100)
        .map(|i| PolicySnapshot {
            policy_id: format!("TEST_{:03}", i),
            stochastic: i < 30,
            cell_index: 0,
            input: actuarial_math::gpu::UlPolicyInputF64 {
                account_value: 5_000.0,
                face_amount: 200_000.0,
                premium_monthly: 0.0,
                attained_age_months: 720 + (i % 20) * 12,
                remaining_months: 600 - (i % 20) * 12,
                policy_month: 1,
                weight: 1.0,
                ..Default::default()
            },
        })
        .collect();

    let mut batches = partition_policies("self_test", 0, &test_policies, 200, 50);
    let self_test_mortality = synthetic_mortality_table();
    for b in &mut batches {
        b.mortality_table = self_test_mortality.clone();
    }
    populate_synthetic_asset_context(&mut batches);

    let det_count: usize = batches
        .iter()
        .filter(|b| !b.requires_stochastic)
        .map(|b| b.policies.len())
        .sum();
    let stoch_count: usize = batches
        .iter()
        .filter(|b| b.requires_stochastic)
        .map(|b| b.policies.len())
        .sum();
    eprintln!(
        "OK ({} batches: {} det + {} stoch policies)",
        batches.len(),
        det_count,
        stoch_count
    );

    // Test 2: Local dispatch execution (must compute all 70 det + 30 stoch = 100 reserves)
    eprint!("2. Local dispatch execution... ");
    let start = std::time::Instant::now();
    let results = dispatcher.dispatch(batches);
    let elapsed = start.elapsed();
    let det_reserves: usize = results
        .iter()
        .filter_map(|r| r.policy_reserves.get("deterministic"))
        .map(|v| v.len())
        .sum();
    let stoch_reserves: usize = results
        .iter()
        .filter_map(|r| r.policy_reserves.get("stochastic"))
        .map(|v| v.len())
        .sum();
    let total_reserves = det_reserves + stoch_reserves;
    if det_reserves != det_count
        || stoch_reserves != stoch_count
        || total_reserves != test_policies.len()
    {
        let msg = format!(
            "expected {} reserves ({} det + {} stoch), got {} ({} det + {} stoch)",
            test_policies.len(),
            det_count,
            stoch_count,
            total_reserves,
            det_reserves,
            stoch_reserves
        );
        eprintln!("FAIL ({msg})");
        anyhow::bail!("{msg}");
    }
    if results.iter().any(|r| r.worker_id.is_empty()) {
        eprintln!("FAIL (empty worker_id)");
        anyhow::bail!("dispatcher returned empty worker_id");
    }
    eprintln!(
        "OK ({} policy-reserves: {} det + {} stoch in {:.1}ms)",
        total_reserves,
        det_reserves,
        stoch_reserves,
        elapsed.as_secs_f64() * 1000.0
    );

    // Test 3: GPU detection (if feature enabled)
    eprint!("3. GPU detection... ");
    #[cfg(feature = "gpu")]
    {
        use actuarial_math::gpu::{
            AggregateReservePaths, GpuInnerLoopConfig, GpuPolicyInput, run_gpu_inner_loop,
        };

        let gpu_policies = vec![GpuPolicyInput {
            account_value: 5_000.0,
            face_amount: 200_000.0,
            premium_monthly: 0.0,
            attained_age_months: 720,
            remaining_months: 600,
            policy_month: 240,
            weight: 1.0,
            ..Default::default()
        }];
        let rates = vec![0.003f32; 600]; // flat 3.6% annual
        let mortality: Vec<f32> = (0..1440)
            .map(|i| {
                (0.0005 * actuarial_math::common::det_math::pow(1.1, i as f64 / 120.0) / 12.0)
                    .min(1.0) as f32
            })
            .collect();
        let lapse_table: Vec<f32> = Vec::new(); // no lapses in self-test

        let config = GpuInnerLoopConfig {
            num_scenarios: 1,
            max_months: 600,
            allow_cpu_fallback: true,
            cpu_threshold: u64::MAX,
            ..Default::default()
        };

        let paths = AggregateReservePaths::flat(&rates, 1, 600, 0.036, config.discount_rate);
        match run_gpu_inner_loop(&gpu_policies, &paths, &mortality, &lapse_table, &config) {
            Ok(result) => {
                if result.used_gpu {
                    eprintln!(
                        "OK (GPU available, reserve=${:.2})",
                        result.stochastic_reserve
                    );
                } else {
                    eprintln!(
                        "OK (CPU fallback, reserve=${:.2})",
                        result.stochastic_reserve
                    );
                }
            }
            Err(e) => {
                eprintln!("FAIL ({})", e);
                anyhow::bail!("GPU inner-loop self-test failed: {e}");
            }
        }
    }
    #[cfg(not(feature = "gpu"))]
    {
        eprintln!("SKIP (gpu feature not enabled)");
    }

    // Test 4: Throughput benchmark
    eprint!("4. Throughput benchmark (1000 policies)... ");
    let bench_policies: Vec<PolicySnapshot> = (0..1000)
        .map(|i| PolicySnapshot {
            policy_id: format!("BENCH_{:04}", i),
            stochastic: false,
            cell_index: 0,
            input: actuarial_math::gpu::UlPolicyInputF64 {
                account_value: 10_000.0,
                face_amount: 200_000.0,
                premium_monthly: 0.0,
                attained_age_months: 720,
                remaining_months: 600,
                policy_month: 1,
                weight: 1.0,
                ..Default::default()
            },
        })
        .collect();
    let mut bench_batches = partition_policies("bench", 0, &bench_policies, 0, 1000);
    for b in &mut bench_batches {
        b.mortality_table = self_test_mortality.clone();
    }
    let bench_start = std::time::Instant::now();
    let bench_results = dispatcher.dispatch(bench_batches);
    let bench_elapsed = bench_start.elapsed();
    let bench_count: usize = bench_results
        .iter()
        .flat_map(|r| r.policy_reserves.values())
        .map(|v| v.len())
        .sum();
    eprintln!(
        "OK ({} reserves in {:.1}ms, {:.0} policies/sec)",
        bench_count,
        bench_elapsed.as_secs_f64() * 1000.0,
        bench_count as f64 / bench_elapsed.as_secs_f64(),
    );

    eprintln!("\n=== All tests passed ===\n");
    Ok(total_reserves)
}

/// Synthetic monthly mortality table (1440 entries, ages 0–120) for worker
/// self-test and benchmark batches only.
fn synthetic_mortality_table() -> Vec<f32> {
    (0..1440u32)
        .map(|age_month| {
            let age_years = age_month as f64 / 12.0;
            let annual_qx = 0.0005 * actuarial_math::common::det_math::pow(1.1, age_years / 10.0);
            (1.0 - actuarial_math::common::det_math::pow(1.0 - annual_qx, 1.0 / 12.0)) as f32
        })
        .collect()
}

fn is_binary_content_type(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| {
            ct.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case(CONTENT_TYPE_BINARY)
        })
        .unwrap_or(false)
}

pub(crate) fn build_worker_router<D: ReserveDispatcher + 'static>(
    dispatcher: Arc<D>,
    metrics: Arc<WorkerMetrics>,
    worker_id: String,
    max_cpu_concurrency: usize,
) -> Router {
    let stochastic_sem = Arc::new(tokio::sync::Semaphore::new(1));
    let cpu_sem = Arc::new(tokio::sync::Semaphore::new(max_cpu_concurrency.max(1)));
    let table_cache = Arc::new(TableSetCache::default());

    let table_set_route = put({
        let table_cache = Arc::clone(&table_cache);
        let metrics = Arc::clone(&metrics);
        move |Path(hash): Path<String>, headers: HeaderMap, body: Bytes| {
            let table_cache = Arc::clone(&table_cache);
            let metrics = Arc::clone(&metrics);
            async move {
                if !is_binary_content_type(&headers) {
                    return (
                        StatusCode::UNSUPPORTED_MEDIA_TYPE,
                        "binary content-type application/octet-stream required",
                    )
                        .into_response();
                }
                // Decode + SHA-256 hash directly over the incoming binary bytes
                // on a blocking thread (no 64 MiB re-serialization and no Tokio
                // I/O thread stall).
                let hash_for_decode = hash.clone();
                let decoded = tokio::task::spawn_blocking(move || {
                    let table_set = TableSet::from_binary(&body)?;
                    if table_set.protocol_version != RESERVE_BATCH_PROTOCOL_VERSION {
                        return Err(format!(
                            "TableSet '{hash_for_decode}' rejected: unsupported protocol_version {} \
                             (expected {RESERVE_BATCH_PROTOCOL_VERSION})",
                            table_set.protocol_version
                        ));
                    }
                    actuarial_math::gpu::KernelRegistry::validate_wire_header(
                        table_set.kernel_id,
                        table_set.schema_fingerprint,
                    )?;
                    let computed = actuarial_math::common::manifest::sha256_hex(&body);
                    if computed != hash_for_decode {
                        return Err(format!(
                            "TableSet hash mismatch: URL hash '{hash_for_decode}' != computed '{computed}'"
                        ));
                    }
                    Ok(table_set)
                })
                .await;
                let table_set = match decoded {
                    Ok(Ok(ts)) => ts,
                    Ok(Err(msg)) => {
                        tracing::error!(hash = %hash, "{msg}");
                        return (StatusCode::BAD_REQUEST, msg).into_response();
                    }
                    Err(e) => {
                        tracing::error!(hash = %hash, error = %e, "TableSet decode task panicked");
                        return (StatusCode::INTERNAL_SERVER_ERROR, "internal decode error")
                            .into_response();
                    }
                };
                if table_cache.insert(hash.clone(), Arc::new(table_set)) {
                    metrics.table_set_uploaded();
                    tracing::info!(table_set_id = %hash, "cached uploaded TableSet");
                }
                (StatusCode::OK, "ok").into_response()
            }
        }
    })
    .layer(DefaultBodyLimit::max(MAX_RESERVE_BATCH_BODY_BYTES));

    let reserve_route = post({
        let dispatcher = Arc::clone(&dispatcher);
        let metrics = Arc::clone(&metrics);
        let worker_id = worker_id.clone();
        let stochastic_sem = Arc::clone(&stochastic_sem);
        let cpu_sem = Arc::clone(&cpu_sem);
        let table_cache = Arc::clone(&table_cache);
        move |headers: HeaderMap, body: Bytes| {
            let dispatcher = Arc::clone(&dispatcher);
            let metrics = Arc::clone(&metrics);
            let worker_id = worker_id.clone();
            let table_cache = Arc::clone(&table_cache);
            async move {
                if !is_binary_content_type(&headers) {
                    return (
                        StatusCode::UNSUPPORTED_MEDIA_TYPE,
                        "binary content-type application/octet-stream required",
                    )
                        .into_response();
                }
                // Decode potentially large (up to 64 MiB) binary batch off the
                // Tokio async I/O threads so /health and /metrics stay fast.
                let mut batch = match tokio::task::spawn_blocking(move || {
                    ReserveBatch::from_binary(&body)
                })
                .await
                {
                    Ok(Ok(b)) => b,
                    Ok(Err(msg)) => {
                        tracing::error!("{msg}");
                        return (StatusCode::BAD_REQUEST, msg).into_response();
                    }
                    Err(e) => {
                        tracing::error!(error = %e, "ReserveBatch decode task panicked");
                        return (StatusCode::INTERNAL_SERVER_ERROR, "internal decode error")
                            .into_response();
                    }
                };

                let sem = if batch.requires_stochastic {
                    Arc::clone(&stochastic_sem)
                } else {
                    Arc::clone(&cpu_sem)
                };
                let batch_id = batch.batch_id.clone();
                let policies = batch.policies.len();
                let stochastic = batch.requires_stochastic;

                // Reject batches from incompatible protocol versions so an old
                // client or worker never silently computes the simplified model
                // under the same tier label.
                if batch.protocol_version != RESERVE_BATCH_PROTOCOL_VERSION {
                    let msg = format!(
                        "reserve batch '{batch_id}' rejected: unsupported protocol_version {} \
                         (expected {RESERVE_BATCH_PROTOCOL_VERSION})",
                        batch.protocol_version
                    );
                    tracing::error!(batch_id = %batch_id, "{msg}");
                    return (StatusCode::BAD_REQUEST, msg).into_response();
                }
                if let Err(reason) = actuarial_math::gpu::KernelRegistry::validate_wire_header(
                    batch.kernel_id,
                    batch.schema_fingerprint,
                ) {
                    let msg = format!("reserve batch '{batch_id}' rejected: {reason}");
                    tracing::error!(batch_id = %batch_id, "{msg}");
                    return (StatusCode::BAD_REQUEST, msg).into_response();
                }

                // Hydrate cached TableSet when the lean batch references table_set_id.
                if let Some(ref ts_id) = batch.table_set_id
                    && batch.mortality_table.is_empty()
                    && batch.assumption_cells.is_empty()
                {
                    match table_cache.get(ts_id) {
                        Some(ts) => {
                            if ts.kernel_id != batch.kernel_id
                                || ts.schema_fingerprint != batch.schema_fingerprint
                            {
                                let msg = format!(
                                    "reserve batch '{batch_id}' rejected: cached table_set '{ts_id}' \
                                     kernel/fingerprint ({}, 0x{:016x}) does not match batch ({}, 0x{:016x})",
                                    ts.kernel_id,
                                    ts.schema_fingerprint,
                                    batch.kernel_id,
                                    batch.schema_fingerprint,
                                );
                                tracing::error!(batch_id = %batch_id, "{msg}");
                                return (StatusCode::BAD_REQUEST, msg).into_response();
                            }
                            metrics.table_set_cache_hit();
                            batch.resolved_tables = Some(ts);
                        }
                        None => {
                            metrics.table_set_cache_miss();
                            let msg = format!(
                                "reserve batch '{batch_id}' rejected: unknown table_set_id '{ts_id}'"
                            );
                            tracing::warn!(batch_id = %batch_id, table_set_id = %ts_id, "{msg}");
                            return (
                                StatusCode::NOT_FOUND,
                                [(MISSING_TABLE_SET_HEADER, ts_id.as_str())],
                                msg,
                            )
                                .into_response();
                        }
                    }
                }

                // A7: Missing mortality table is a hard client error (HTTP 400),
                // never a silent HTTP 200 with empty reserves.
                if !batch.policies.is_empty() && batch.has_missing_mortality() {
                    let msg = format!(
                        "reserve batch '{batch_id}' rejected: mortality_table is required \
                         for non-empty batches (never fabricated)"
                    );
                    tracing::error!(batch_id = %batch_id, "{msg}");
                    return (StatusCode::BAD_REQUEST, msg).into_response();
                }

                tracing::info!(
                    batch_id = %batch_id,
                    policies,
                    stochastic,
                    "received reserve batch",
                );

                // Bound concurrent GPU/CPU dispatches and move heavy synchronous
                // Rayon/wgpu work off the Tokio I/O threads so /health and
                // /metrics remain responsive. RAII guard ensures active_batches
                // always decrements on panic, error, or client disconnect.
                let _permit = sem
                    .acquire_owned()
                    .await
                    .expect("worker compute semaphore never closes");
                let _active_guard = metrics.start_batch();

                let dispatch_worker_id = worker_id.clone();
                let dispatch_batch_id = batch_id.clone();
                let dispatch_result = tokio::task::spawn_blocking(move || {
                    let results = dispatcher.dispatch(vec![batch]);
                    let Some(mut result) = results.into_iter().next() else {
                        return Err(format!(
                            "reserve batch '{dispatch_batch_id}' failed: dispatcher returned no BatchResult"
                        ));
                    };
                    if result.worker_id.is_empty() {
                        result.worker_id = dispatch_worker_id;
                    }
                    let encoded = serde_json::to_vec(&result)
                        .map_err(|e| format!("response serialization error: {e}"))?;
                    Ok((
                        result.elapsed,
                        result.used_gpu,
                        result.model_tier,
                        result.worker_id,
                        encoded,
                    ))
                })
                .await;

                match dispatch_result {
                    Ok(Ok((elapsed, used_gpu, model_tier, res_worker_id, bytes))) => {
                        metrics.record_batch_completed(policies as u64, elapsed, used_gpu);
                        tracing::info!(
                            batch_id = %batch_id,
                            elapsed_ms = elapsed.as_secs_f64() * 1000.0,
                            used_gpu,
                            model_tier = model_tier.as_str(),
                            worker_id = %res_worker_id,
                            "completed reserve batch",
                        );
                        (
                            StatusCode::OK,
                            [(CONTENT_TYPE, "application/json")],
                            bytes,
                        )
                            .into_response()
                    }
                    Ok(Err(msg)) => {
                        metrics.record_batch_failed();
                        tracing::error!(batch_id = %batch_id, "{msg}");
                        (StatusCode::INTERNAL_SERVER_ERROR, msg).into_response()
                    }
                    Err(e) => {
                        metrics.record_batch_failed();
                        tracing::error!(batch_id = %batch_id, error = %e, "reserve batch task panicked");
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            format!("reserve batch '{batch_id}' failed: dispatch task panicked"),
                        )
                            .into_response()
                    }
                }
            }
        }
    })
    .layer(DefaultBodyLimit::max(MAX_RESERVE_BATCH_BODY_BYTES));

    Router::new()
        .route("/reserve-batch", reserve_route)
        .route("/table-sets/{hash}", table_set_route)
        .route("/health", get(|| async { "ok" }))
        .route(
            "/metrics",
            get({
                let metrics = Arc::clone(&metrics);
                move || {
                    let metrics = Arc::clone(&metrics);
                    async move {
                        (
                            [(CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")],
                            metrics.to_prometheus(),
                        )
                    }
                }
            }),
        )
}

pub(crate) fn run_serve_worker(
    bind: String,
    port: u16,
    self_test: bool,
    use_gpu: bool,
) -> ExitCode {
    let worker_id = resolve_worker_id(&bind, port);

    if self_test && run_worker_self_test(&worker_id).is_err() {
        return ExitCode::from(1);
    }

    let rt = tokio::runtime::Runtime::new().expect("Tokio runtime");
    rt.block_on(async {
        let dispatcher = Arc::new(
            LocalDispatcher::with_worker_id(worker_id.clone()).with_use_gpu(use_gpu),
        );
        let metrics = Arc::new(WorkerMetrics::new());
        let cpu_concurrency = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(1, 8);
        let app = build_worker_router(dispatcher, metrics, worker_id.clone(), cpu_concurrency);

        let addr = format!("{}:{}", bind, port);
        tracing::info!(
            addr = %addr,
            worker_id = %worker_id,
            use_gpu,
            "reserve worker listening"
        );
        tracing::info!("  POST /reserve-batch     — accept reserve computation batches (binary application/octet-stream, max 64 MiB)");
        tracing::info!("  PUT  /table-sets/{{hash}} — upload content-addressed static TableSet (binary application/octet-stream)");
        tracing::info!("  GET  /health            — health check");
        tracing::info!("  GET  /metrics           — Prometheus metrics");

        let listener = tokio::net::TcpListener::bind(&addr)
            .await
            .expect("Failed to bind");
        axum::serve(listener, app).await.expect("Server error");
    });

    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use insurance_core::alm::reserve_dispatch::BatchResult;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

    struct DuplexListener {
        rx: tokio::sync::mpsc::UnboundedReceiver<DuplexStream>,
    }

    impl axum::serve::Listener for DuplexListener {
        type Io = DuplexStream;
        type Addr = ();

        async fn accept(&mut self) -> (Self::Io, Self::Addr) {
            match self.rx.recv().await {
                Some(stream) => (stream, ()),
                None => std::future::pending().await,
            }
        }

        fn local_addr(&self) -> std::io::Result<Self::Addr> {
            Ok(())
        }
    }

    async fn send_raw_http_with_headers(
        tx: &tokio::sync::mpsc::UnboundedSender<DuplexStream>,
        method: &str,
        path: &str,
        content_type: &str,
        body: &[u8],
    ) -> (u16, String, Vec<u8>) {
        let (client, server) = tokio::io::duplex(8 * 1024 * 1024);
        tx.send(server).expect("server running");
        let (mut read_half, mut write_half) = tokio::io::split(client);
        let header = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        // Write and read concurrently so large bodies never deadlock the duplex buffer.
        let write_fut = async {
            write_half.write_all(header.as_bytes()).await.unwrap();
            if !body.is_empty() {
                write_half.write_all(body).await.unwrap();
            }
            write_half.flush().await.unwrap();
        };
        let mut raw_resp = Vec::new();
        let read_fut = async {
            read_half.read_to_end(&mut raw_resp).await.unwrap();
        };
        tokio::join!(write_fut, read_fut);

        let sep = raw_resp
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP header separator");
        let head_str = std::str::from_utf8(&raw_resp[..sep]).expect("utf8 headers");
        let status_line = head_str.lines().next().expect("status line");
        let code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .expect("status code token")
            .parse()
            .expect("numeric status code");
        (code, head_str.to_string(), raw_resp[sep + 4..].to_vec())
    }

    async fn send_raw_http(
        tx: &tokio::sync::mpsc::UnboundedSender<DuplexStream>,
        method: &str,
        path: &str,
        body: &[u8],
    ) -> (u16, Vec<u8>) {
        let (code, _headers, body) =
            send_raw_http_with_headers(tx, method, path, "application/json", body).await;
        (code, body)
    }

    #[test]
    fn self_test_computes_all_100_reserves_including_stochastic() {
        let count = run_worker_self_test("self-test-node:9090").expect("self-test must pass");
        assert_eq!(
            count, 100,
            "70 deterministic + 30 stochastic reserves must all succeed"
        );
    }

    #[tokio::test]
    async fn worker_router_accepts_20k_policy_payload_above_2mib_and_stamps_worker_id() {
        let worker_id = "test-worker:9090".to_string();
        let dispatcher = Arc::new(LocalDispatcher::with_worker_id(worker_id.clone()));
        let metrics = Arc::new(WorkerMetrics::new());
        let app = build_worker_router(dispatcher, metrics, worker_id.clone(), 2);

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(DuplexListener { rx }, app).await;
        });

        let policies: Vec<PolicySnapshot> = (0..25_000)
            .map(|i| PolicySnapshot {
                policy_id: format!("LARGE_POLICY_IDENTIFIER_{i:06}"),
                stochastic: false,
                cell_index: 0,
                input: actuarial_math::gpu::UlPolicyInputF64 {
                    account_value: 10_000.0 + (i % 100) as f64,
                    face_amount: 200_000.0,
                    premium_monthly: 0.0,
                    attained_age_months: 720,
                    remaining_months: 12,
                    policy_month: 1,
                    weight: 1.0,
                    ..Default::default()
                },
            })
            .collect();
        let mut batches = partition_policies("large_blk", 0, &policies, 0, 30_000);
        assert_eq!(batches.len(), 1);
        batches[0].params.max_months = 12;
        batches[0].mortality_table = synthetic_mortality_table();

        let body_bytes = batches[0]
            .to_binary(true)
            .expect("serialize 25k binary batch");
        assert!(
            body_bytes.len() > 2 * 1024 * 1024,
            "25k-policy binary payload ({} bytes) must exceed Axum's default 2 MiB limit",
            body_bytes.len()
        );

        // Concurrent health probe + >2 MiB reserve-batch POST:
        let (batch_out, health_out) = tokio::join!(
            send_raw_http_with_headers(
                &tx,
                "POST",
                "/reserve-batch",
                CONTENT_TYPE_BINARY,
                &body_bytes
            ),
            send_raw_http(&tx, "GET", "/health", b""),
        );
        assert_eq!(health_out.0, 200);
        assert_eq!(health_out.1, b"ok");

        assert_eq!(
            batch_out.0, 200,
            "64 MiB DefaultBodyLimit must accept >2 MiB 25k-policy batch"
        );
        let parsed: BatchResult =
            serde_json::from_slice(&batch_out.2).expect("parse BatchResult JSON");
        assert_eq!(parsed.worker_id, worker_id);
        assert_eq!(parsed.policy_reserves["deterministic"].len(), 25_000);

        server_task.abort();
    }

    #[tokio::test]
    async fn worker_router_rejects_missing_mortality_table_with_400() {
        let worker_id = "test-worker:9090".to_string();
        let dispatcher = Arc::new(LocalDispatcher::with_worker_id(worker_id.clone()));
        let metrics = Arc::new(WorkerMetrics::new());
        let app = build_worker_router(dispatcher, metrics, worker_id, 2);

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(DuplexListener { rx }, app).await;
        });

        let policies = vec![PolicySnapshot {
            policy_id: "NO_MORT_P1".to_string(),
            stochastic: false,
            cell_index: 0,
            input: actuarial_math::gpu::UlPolicyInputF64 {
                account_value: 10_000.0,
                face_amount: 200_000.0,
                attained_age_months: 720,
                remaining_months: 12,
                policy_month: 1,
                weight: 1.0,
                ..Default::default()
            },
        }];
        let batches = partition_policies("no_mort_blk", 0, &policies, 0, 100);
        let body_bytes = batches[0].to_binary(true).expect("serialize binary batch");

        let (status, _, body) = send_raw_http_with_headers(
            &tx,
            "POST",
            "/reserve-batch",
            CONTENT_TYPE_BINARY,
            &body_bytes,
        )
        .await;
        assert_eq!(
            status, 400,
            "missing mortality_table must return HTTP 400 Bad Request, got {status}"
        );
        let body_str = String::from_utf8_lossy(&body);
        assert!(
            body_str.contains("mortality_table is required"),
            "400 body should explain missing mortality_table: {body_str}"
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn worker_router_rejects_mismatched_protocol_version_with_400() {
        let worker_id = "test-worker:9090".to_string();
        let dispatcher = Arc::new(LocalDispatcher::with_worker_id(worker_id.clone()));
        let metrics = Arc::new(WorkerMetrics::new());
        let app = build_worker_router(dispatcher, metrics, worker_id, 2);

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(DuplexListener { rx }, app).await;
        });

        let policies = vec![PolicySnapshot {
            policy_id: "OLD_PROTO_P1".to_string(),
            stochastic: false,
            cell_index: 0,
            input: actuarial_math::gpu::UlPolicyInputF64 {
                account_value: 10_000.0,
                face_amount: 200_000.0,
                attained_age_months: 720,
                remaining_months: 12,
                policy_month: 1,
                weight: 1.0,
                ..Default::default()
            },
        }];
        let mut batches = partition_policies("old_proto_blk", 0, &policies, 0, 100);
        batches[0].mortality_table = synthetic_mortality_table();
        let mut body_bytes = batches[0].to_binary(true).expect("serialize binary batch");
        body_bytes[8..12].copy_from_slice(&0_u32.to_le_bytes());

        let (status, _, body) = send_raw_http_with_headers(
            &tx,
            "POST",
            "/reserve-batch",
            CONTENT_TYPE_BINARY,
            &body_bytes,
        )
        .await;
        assert_eq!(
            status, 400,
            "mismatched protocol_version must return HTTP 400 Bad Request, got {status}"
        );
        let body_str = String::from_utf8_lossy(&body);
        assert!(
            body_str.contains("protocol_version"),
            "400 body should explain protocol mismatch: {body_str}"
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn worker_router_rejects_json_with_415_unsupported_media_type() {
        let worker_id = "test-worker:9090".to_string();
        let dispatcher = Arc::new(LocalDispatcher::with_worker_id(worker_id.clone()));
        let metrics = Arc::new(WorkerMetrics::new());
        let app = build_worker_router(dispatcher, metrics, worker_id, 2);

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(DuplexListener { rx }, app).await;
        });

        let (status_batch, _) = send_raw_http(&tx, "POST", "/reserve-batch", b"{}").await;
        assert_eq!(status_batch, 415);
        let (status_ts, _) = send_raw_http(&tx, "PUT", "/table-sets/abc", b"{}").await;
        assert_eq!(status_ts, 415);

        server_task.abort();
    }

    #[tokio::test]
    async fn worker_router_caches_binary_table_set_and_hydrates_lean_batches() {
        let worker_id = "test-worker:9090".to_string();
        let dispatcher = Arc::new(LocalDispatcher::with_worker_id(worker_id.clone()));
        let metrics = Arc::new(WorkerMetrics::new());
        let app = build_worker_router(dispatcher, metrics, worker_id, 2);

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(DuplexListener { rx }, app).await;
        });

        let ts = TableSet {
            protocol_version: RESERVE_BATCH_PROTOCOL_VERSION,
            mortality_table: synthetic_mortality_table(),
            aux: actuarial_math::gpu::AuxTableSet {
                lapse_table: vec![0.004_f32; 120],
                banded_coi_table: vec![100_000.0, 1.0, 0.0, 0.90],
                ..Default::default()
            },
            ..Default::default()
        };
        let (ts_bin, ts_hash) = ts.to_binary_and_hash();

        let policies: Vec<PolicySnapshot> = (0..10)
            .map(|i| PolicySnapshot {
                policy_id: format!("BIN_P_{i:02}"),
                stochastic: false,
                cell_index: 0,
                input: actuarial_math::gpu::UlPolicyInputF64 {
                    account_value: 15_000.0 + i as f64 * 500.0,
                    face_amount: 250_000.0,
                    attained_age_months: 600,
                    remaining_months: 60,
                    policy_month: 12,
                    weight: 1.0,
                    ..Default::default()
                },
            })
            .collect();
        let mut inline_batches = partition_policies("bin_blk", 0, &policies, 0, 100);
        inline_batches[0].params.max_months = 60;
        inline_batches[0].mortality_table = ts.mortality_table.clone();
        inline_batches[0].aux.lapse_table = ts.aux.lapse_table.clone();
        inline_batches[0].aux.banded_coi_table = ts.aux.banded_coi_table.clone();

        // Reference inline binary batch.
        let inline_body = inline_batches[0].to_binary(true).unwrap();
        let (status_inline, _, resp_inline) = send_raw_http_with_headers(
            &tx,
            "POST",
            "/reserve-batch",
            CONTENT_TYPE_BINARY,
            &inline_body,
        )
        .await;
        assert_eq!(status_inline, 200);
        let parsed_json: BatchResult = serde_json::from_slice(&resp_inline).unwrap();

        // 1. Lean binary batch BEFORE PUT -> 404 + x-rips-missing-table-set.
        let lean_body = inline_batches[0].to_binary_lean(Some(&ts_hash)).unwrap();
        let (status_miss, hdrs_miss, _) = send_raw_http_with_headers(
            &tx,
            "POST",
            "/reserve-batch",
            CONTENT_TYPE_BINARY,
            &lean_body,
        )
        .await;
        assert_eq!(status_miss, 404);
        assert!(
            hdrs_miss
                .to_ascii_lowercase()
                .contains(&format!("{MISSING_TABLE_SET_HEADER}: {ts_hash}")),
            "404 headers must include {MISSING_TABLE_SET_HEADER}: {hdrs_miss}"
        );

        // 2. PUT /table-sets/{wrong_hash} -> 400 Bad Request.
        let (status_bad_hash, _, _) = send_raw_http_with_headers(
            &tx,
            "PUT",
            "/table-sets/0000000000000000",
            CONTENT_TYPE_BINARY,
            &ts_bin,
        )
        .await;
        assert_eq!(status_bad_hash, 400);

        // 3. PUT /table-sets/{ts_hash} -> 200 OK.
        let (status_put, _, _) = send_raw_http_with_headers(
            &tx,
            "PUT",
            &format!("/table-sets/{ts_hash}"),
            CONTENT_TYPE_BINARY,
            &ts_bin,
        )
        .await;
        assert_eq!(status_put, 200);

        // 4. Lean binary POST after upload -> 200 OK, bit-identical reserves.
        let (status_hit, _, resp_hit) = send_raw_http_with_headers(
            &tx,
            "POST",
            "/reserve-batch",
            CONTENT_TYPE_BINARY,
            &lean_body,
        )
        .await;
        assert_eq!(status_hit, 200);
        let parsed_hit: BatchResult = serde_json::from_slice(&resp_hit).unwrap();
        assert_eq!(
            parsed_hit.policy_reserves["deterministic"].len(),
            parsed_json.policy_reserves["deterministic"].len()
        );
        for (a, b) in parsed_hit.policy_reserves["deterministic"]
            .iter()
            .zip(parsed_json.policy_reserves["deterministic"].iter())
        {
            assert_eq!(a.0, b.0);
            assert_eq!(a.1.to_bits(), b.1.to_bits());
        }

        // 5. Binary batch with protocol_version = 0 -> 400.
        let mut bad_proto_bin = lean_body.clone();
        bad_proto_bin[8..12].copy_from_slice(&0_u32.to_le_bytes());
        let (status_bad_proto, _, _) = send_raw_http_with_headers(
            &tx,
            "POST",
            "/reserve-batch",
            CONTENT_TYPE_BINARY,
            &bad_proto_bin,
        )
        .await;
        assert_eq!(status_bad_proto, 400);

        // 5b. Binary batch with unknown kernel_id tag -> 400.
        let mut bad_kernel_bin = lean_body.clone();
        bad_kernel_bin[12..16].copy_from_slice(&99_u32.to_le_bytes());
        let (status_bad_kernel, _, body_bad_kernel) = send_raw_http_with_headers(
            &tx,
            "POST",
            "/reserve-batch",
            CONTENT_TYPE_BINARY,
            &bad_kernel_bin,
        )
        .await;
        assert_eq!(status_bad_kernel, 400);
        assert!(String::from_utf8_lossy(&body_bad_kernel).contains("kernel_id"));

        // 5c. Binary batch with mismatched schema_fingerprint -> 400.
        let mut bad_fp_bin = lean_body.clone();
        bad_fp_bin[16] ^= 0xff;
        let (status_bad_fp, _, body_bad_fp) = send_raw_http_with_headers(
            &tx,
            "POST",
            "/reserve-batch",
            CONTENT_TYPE_BINARY,
            &bad_fp_bin,
        )
        .await;
        assert_eq!(status_bad_fp, 400);
        assert!(String::from_utf8_lossy(&body_bad_fp).contains("schema_fingerprint"));

        // 5d. PUT /table-sets/{hash} with mismatched schema_fingerprint -> 400.
        let mut bad_ts_fp = ts_bin.clone();
        bad_ts_fp[16] ^= 0xff;
        let bad_ts_hash = actuarial_math::common::manifest::sha256_hex(&bad_ts_fp);
        let (status_bad_ts_fp, _, body_bad_ts_fp) = send_raw_http_with_headers(
            &tx,
            "PUT",
            &format!("/table-sets/{bad_ts_hash}"),
            CONTENT_TYPE_BINARY,
            &bad_ts_fp,
        )
        .await;
        assert_eq!(status_bad_ts_fp, 400);
        assert!(String::from_utf8_lossy(&body_bad_ts_fp).contains("schema_fingerprint"));

        // 6. Prometheus metrics reflect upload, hit, and miss.
        let (status_m, metrics_body) = send_raw_http(&tx, "GET", "/metrics", b"").await;
        assert_eq!(status_m, 200);
        let metrics_text = String::from_utf8_lossy(&metrics_body);
        assert!(metrics_text.contains("rips_worker_table_sets_uploaded_total 1"));
        assert!(metrics_text.contains("rips_worker_table_set_cache_hits_total 1"));
        assert!(metrics_text.contains("rips_worker_table_set_cache_misses_total 1"));

        server_task.abort();
    }

    #[tokio::test]
    async fn worker_router_accepts_100k_policy_binary_batch_under_64mib() {
        let worker_id = "test-worker:9090".to_string();
        let dispatcher = Arc::new(LocalDispatcher::with_worker_id(worker_id));
        let metrics = Arc::new(WorkerMetrics::new());
        let app = build_worker_router(dispatcher, metrics, "test-worker:9090".to_string(), 2);

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(DuplexListener { rx }, app).await;
        });

        let ts = TableSet {
            protocol_version: RESERVE_BATCH_PROTOCOL_VERSION,
            mortality_table: synthetic_mortality_table(),
            ..Default::default()
        };
        let (ts_bin, ts_hash) = ts.to_binary_and_hash();
        let (put_status, _, _) = send_raw_http_with_headers(
            &tx,
            "PUT",
            &format!("/table-sets/{ts_hash}"),
            CONTENT_TYPE_BINARY,
            &ts_bin,
        )
        .await;
        assert_eq!(put_status, 200);

        let policies: Vec<PolicySnapshot> = (0..100_000)
            .map(|i| PolicySnapshot {
                policy_id: format!("BIG_BIN_POLICY_{i:06}"),
                stochastic: false,
                cell_index: 0,
                input: actuarial_math::gpu::UlPolicyInputF64 {
                    account_value: 10_000.0 + (i % 100) as f64,
                    face_amount: 200_000.0,
                    premium_monthly: 0.0,
                    attained_age_months: 720,
                    remaining_months: 1,
                    policy_month: 1,
                    weight: 1.0,
                    ..Default::default()
                },
            })
            .collect();
        let mut batches = partition_policies("blk_100k", 0, &policies, 0, 120_000);
        assert_eq!(batches.len(), 1);
        batches[0].params.max_months = 1;
        let lean_body = batches[0].to_binary_lean(Some(&ts_hash)).unwrap();
        assert!(
            lean_body.len() < MAX_RESERVE_BATCH_BODY_BYTES / 2,
            "100k binary batch ({} bytes) must fit easily under 64 MiB",
            lean_body.len()
        );

        let (post_status, _, resp_body) = send_raw_http_with_headers(
            &tx,
            "POST",
            "/reserve-batch",
            CONTENT_TYPE_BINARY,
            &lean_body,
        )
        .await;
        assert_eq!(post_status, 200);
        let parsed: BatchResult = serde_json::from_slice(&resp_body).unwrap();
        assert_eq!(parsed.policy_reserves["deterministic"].len(), 100_000);

        server_task.abort();
    }

    struct PanickingDispatcher;
    impl ReserveDispatcher for PanickingDispatcher {
        fn dispatch(&self, _batches: Vec<ReserveBatch>) -> Vec<BatchResult> {
            panic!("simulated kernel panic");
        }

        fn name(&self) -> &str {
            "panicking-test"
        }

        fn has_gpu(&self) -> bool {
            false
        }
    }

    struct EmptyDispatcher;
    impl ReserveDispatcher for EmptyDispatcher {
        fn dispatch(&self, _batches: Vec<ReserveBatch>) -> Vec<BatchResult> {
            Vec::new()
        }

        fn name(&self) -> &str {
            "empty-test"
        }

        fn has_gpu(&self) -> bool {
            false
        }
    }

    fn valid_single_policy_binary_batch(batch_id: &str) -> Vec<u8> {
        let policies = vec![PolicySnapshot {
            policy_id: "P001".to_string(),
            stochastic: false,
            cell_index: 0,
            input: actuarial_math::gpu::UlPolicyInputF64 {
                account_value: 5_000.0,
                face_amount: 100_000.0,
                premium_monthly: 0.0,
                attained_age_months: 600,
                remaining_months: 12,
                policy_month: 1,
                weight: 1.0,
                ..Default::default()
            },
        }];
        let mut batches = partition_policies(batch_id, 0, &policies, 0, 100);
        batches[0].mortality_table = synthetic_mortality_table();
        batches[0].to_binary(true).unwrap()
    }

    #[tokio::test]
    async fn worker_returns_http_500_on_spawn_blocking_panic_and_decrements_active_batches() {
        let metrics = Arc::new(WorkerMetrics::new());
        let app = build_worker_router(
            Arc::new(PanickingDispatcher),
            Arc::clone(&metrics),
            "panic-worker:9090".to_string(),
            2,
        );
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(DuplexListener { rx }, app).await;
        });

        let body = valid_single_policy_binary_batch("blk_panic");
        let (status, _, _) =
            send_raw_http_with_headers(&tx, "POST", "/reserve-batch", CONTENT_TYPE_BINARY, &body)
                .await;
        assert_eq!(status, 500, "panicking dispatch must return HTTP 500");

        let prom = metrics.to_prometheus();
        assert!(prom.contains("rips_worker_batches_failed_total 1"));
        assert!(prom.contains("rips_worker_batches_processed_total 0"));
        assert!(prom.contains("rips_worker_active_batches 0"));

        server_task.abort();
    }

    #[tokio::test]
    async fn worker_returns_http_500_on_empty_dispatch_result() {
        let metrics = Arc::new(WorkerMetrics::new());
        let app = build_worker_router(
            Arc::new(EmptyDispatcher),
            Arc::clone(&metrics),
            "empty-worker:9090".to_string(),
            2,
        );
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(DuplexListener { rx }, app).await;
        });

        let body = valid_single_policy_binary_batch("blk_empty");
        let (status, _, _) =
            send_raw_http_with_headers(&tx, "POST", "/reserve-batch", CONTENT_TYPE_BINARY, &body)
                .await;
        assert_eq!(status, 500, "empty dispatch result must return HTTP 500");

        let prom = metrics.to_prometheus();
        assert!(prom.contains("rips_worker_batches_failed_total 1"));
        assert!(prom.contains("rips_worker_batches_processed_total 0"));
        assert!(prom.contains("rips_worker_active_batches 0"));

        server_task.abort();
    }
}
