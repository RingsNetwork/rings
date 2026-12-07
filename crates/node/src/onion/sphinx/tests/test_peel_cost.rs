//! The benchmark gate of #840 / #1404: the cost of peeling one hybrid KEM-Sphinx cell at a relay,
//! natively and on `wasm32`.

use core::hint::black_box;

use chacha20::cipher::KeyIvInit;
use chacha20::cipher::StreamCipher;
use chacha20::ChaCha20;
use hkdf::HkdfExtract;
use hmac::Hmac;
use hmac::KeyInit;
use hmac::Mac;
use rand::rngs::StdRng;
use rand::RngCore;
use rings_aez::Tweak;
use rings_core::crypto::hybrid::kem::Secp256k1MlKem768SecretKey;
use sha2::Sha256;
use web_time::Instant;

use super::admitted;
use super::fixture_keys;
use super::fixture_rng;
use super::fixture_route;
use crate::onion::loop_shape::MAX_ONION_LOOP_HOPS;
use crate::onion::sphinx::cell::OnionCell;
use crate::onion::sphinx::cell::OnionStep;
use crate::onion::sphinx::class::OnionLoopClass;
use crate::onion::sphinx::header::OnionHeader;
use crate::onion::sphinx::header::ONION_HEADER_ROUTING_BYTES;
use crate::onion::sphinx::header::ONION_KEM_DOMAIN;
use crate::onion::sphinx::layer::ONION_LAYER_BYTES;
use crate::onion::sphinx::seed::OnionCarrySeed;
use crate::onion::sphinx::seed::OnionSegmentSeed;

/// Untimed passes per row before measuring.
const WARM_UP: u32 = 100;

/// Timed passes per row.
const RUNS: u32 = 500;

/// Mean microseconds per pass of `run`, after `WARM_UP` untimed passes.
fn microseconds_per_run(mut run: impl FnMut()) -> f64 {
    (0..WARM_UP).for_each(|_| run());
    let start = Instant::now();
    (0..RUNS).for_each(|_| run());
    start.elapsed().as_secs_f64() * 1_000_000.0 / f64::from(RUNS)
}

/// Every row of the report: `(operation, us per pass)`, components first, then the real paths.
fn measure() -> Vec<(&'static str, f64)> {
    let mut rng = fixture_rng(40);
    let class = OnionLoopClass::DEFAULT;
    let keys = fixture_keys(MAX_ONION_LOOP_HOPS);
    let (header, _) =
        OnionHeader::build(&fixture_route(40, &keys), class, &mut rng).expect("build the header");
    let key = &keys[0];
    let peeled = header.peel(class, key).expect("peel");
    let (_, segment) = OnionSegmentSeed::draw(&mut rng).expect("strong segment");
    let (cell, _) = OnionCell::client(
        &fixture_route(40, &keys),
        class,
        &segment,
        b"value",
        &mut rng,
    )
    .expect("client cell");
    let passes = usize::try_from(WARM_UP + RUNS).expect("pass count fits usize");
    let cells = vec![cell.into_bytes(); passes];

    let mut rows = component_rows(key, &peeled.layer.inbound, &mut rng);
    rows.extend(real_path_rows(key, &header, cells));
    rows
}

/// Time each primitive of one hybrid KEM-Sphinx cell alone.
fn component_rows(
    key: &Secp256k1MlKem768SecretKey,
    inbound: &OnionCarrySeed,
    rng: &mut StdRng,
) -> Vec<(&'static str, f64)> {
    let class = OnionLoopClass::DEFAULT;
    let carry_key = inbound.key().expect("strong key");
    let mut slot = vec![0; class.carry_bytes()];
    rng.fill_bytes(&mut slot);
    let (capsule, _) = key
        .public_key_ref()
        .encapsulate_with_rng(ONION_KEM_DOMAIN, rng)
        .expect("encapsulate");
    let mut stream = vec![0_u8; ONION_HEADER_ROUTING_BYTES + ONION_LAYER_BYTES];
    let mut routing = vec![0_u8; ONION_HEADER_ROUTING_BYTES];
    rng.fill_bytes(&mut routing);
    let mut okm = [0_u8; 64];

    vec![
        (
            "Hybrid KEM decaps (k256 + ML-KEM-768)",
            microseconds_per_run(|| {
                black_box(
                    key.decapsulate(ONION_KEM_DOMAIN, black_box(&capsule))
                        .expect("decaps"),
                );
            }),
        ),
        (
            "HKDF schedule",
            microseconds_per_run(|| {
                let mut extract = HkdfExtract::<Sha256>::new(Some(b"salt".as_slice()));
                extract.input_ikm(black_box([7_u8; 1153].as_slice()));
                let (_, kdf) = extract.finalize();
                for info in [b"prg".as_slice(), b"mac"] {
                    kdf.expand(info, &mut okm).expect("HKDF length");
                }
                black_box(&okm);
            }),
        ),
        (
            "PRG ChaCha20 (M + Ĥ·L)",
            microseconds_per_run(|| {
                ChaCha20::new(&[7_u8; 32].into(), &[0_u8; 12].into())
                    .apply_keystream(black_box(stream.as_mut_slice()));
                black_box(&stream);
            }),
        ),
        (
            "MAC HMAC-SHA256 b ‖ B",
            microseconds_per_run(|| {
                let mut mac =
                    <Hmac<Sha256> as KeyInit>::new_from_slice(&[7_u8; 64]).expect("HMAC key");
                mac.update(&class.mac_label());
                mac.update(black_box(routing.as_slice()));
                black_box(mac.finalize());
            }),
        ),
        (
            "carry key KDF_48 + AEZ setup",
            microseconds_per_run(|| {
                black_box(black_box(inbound).key().expect("strong key"));
            }),
        ),
        (
            "AEZ decipher C_32KiB",
            microseconds_per_run(|| {
                carry_key
                    .aez()
                    .decipher(Tweak::EMPTY, black_box(slot.as_mut_slice()));
            }),
        ),
    ]
}

/// Time the real code paths: header peel alone, and a whole relayed cell.
fn real_path_rows(
    key: &Secp256k1MlKem768SecretKey,
    header: &OnionHeader,
    cells: Vec<Vec<u8>>,
) -> Vec<(&'static str, f64)> {
    let class = OnionLoopClass::DEFAULT;
    let mut cells = cells.into_iter();
    vec![
        (
            "header peel (real path)",
            microseconds_per_run(|| {
                black_box(black_box(header).peel(class, key).expect("peel"));
            }),
        ),
        (
            "whole cell: parse, peel, relay, encode",
            microseconds_per_run(|| {
                let bytes = cells.next().expect("one prepared cell per pass");
                let admitted = admitted(black_box(bytes), key);
                black_box(match admitted.step().expect("relay step") {
                    OnionStep::Relayed { cell, .. } => cell.into_bytes(),
                    OnionStep::Consumed { .. } => Vec::new(),
                });
            }),
        ),
    ]
}

/// Render a measurement table.
fn report(target: &str, rows: &[(&'static str, f64)]) -> String {
    rows.iter().fold(
        format!("peel cost ({target}, {RUNS} runs per row after {WARM_UP} warm-up runs)"),
        |table, (operation, micros)| {
            format!(
                "{table}\n  {operation:<40} {micros:>9.1} us  {:>9.0} /s",
                1_000_000.0 / micros
            )
        },
    )
}

#[cfg(rings_native)]
#[test]
#[ignore = "benchmark"]
fn bench_peel_cost() {
    println!("{}", report("native", &measure()));
}

#[cfg(rings_browser)]
mod browser {
    use wasm_bindgen_test::console_log;
    use wasm_bindgen_test::wasm_bindgen_test;
    use wasm_bindgen_test::wasm_bindgen_test_configure;

    use super::measure;
    use super::report;

    wasm_bindgen_test_configure!(run_in_browser);

    #[wasm_bindgen_test]
    #[ignore = "benchmark"]
    fn bench_peel_cost() {
        console_log!("{}", report("wasm32", &measure()));
    }
}
