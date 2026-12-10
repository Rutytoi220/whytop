#[path = "../src/sampler.rs"]
#[allow(dead_code)]
mod sampler;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

#[test]
fn samples_near_ten_hz() {
    let state = Arc::new(RwLock::new(sampler::AppState::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let handle = sampler::spawn(state.clone(), stop.clone()).expect("spawn sampler");
    std::thread::sleep(Duration::from_millis(1600));
    stop.store(true, Ordering::SeqCst);
    handle.join().expect("sampler join");
    let st = state.read().unwrap();
    eprintln!(
        "ticks={} errors={} last_error={:?}",
        st.ticks.len(),
        st.sample_errors,
        st.last_error
    );
    assert!(st.ticks.len() >= 9, "only {} ticks in 1.6s", st.ticks.len());
    let _ = st.ncpu;
    let last = st.ticks.back().expect("tick");
    assert!(last.total_cpu >= 0.0 && last.total_cpu <= 100.0);
    assert!(!last.procs.is_empty(), "no processes sampled");
}
