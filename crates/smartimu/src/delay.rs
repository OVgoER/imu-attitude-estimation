#[cfg(feature = "esp")]
use embassy_time::{Duration, Timer};

#[cfg(feature = "esp")]
pub async fn delay_ms(ms: u64) {
    Timer::after(Duration::from_millis(ms)).await;
}

#[cfg(all(feature = "std", not(feature = "esp")))]
pub async fn delay_ms(ms: u64) {
    std::thread::sleep(std::time::Duration::from_millis(ms));
}
