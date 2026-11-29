#![no_std]
#![no_main]

use defmt_rtt as _;
use panic_probe as _;

use embassy_executor::Spawner;
use embassy_rp::uart;
use embassy_rp::watchdog::{ResetReason, Watchdog};
use embassy_time::{Duration, Instant, Timer};
use garagelight_app::radio::{self, RadioPeripherals};
use garagelight_app::{
    ble, blobs, health, highpri, lamp, logging, logln, net, ota, selftest, sensors, telemetry,
    update,
};

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    // First thing: the static heap must be ready before anything can allocate
    // (the OTA TLS client's RSA verification allocates).
    garagelight_app::heap::init();

    let p = embassy_rp::init(Default::default());

    let tx = uart::UartTx::new_blocking(p.UART0, p.PIN_0, uart::Config::default());
    logging::init(tx);

    let mut wd = Watchdog::new(p.WATCHDOG);
    let reset_reason = match wd.reset_reason() {
        Some(ResetReason::Forced) => "watchdog-forced",
        Some(ResetReason::TimedOut) => "watchdog-timeout",
        None => "power-on-or-debugger",
    };
    let sw_reason = garagelight_core::decode_scratch(wd.get_scratch(0));
    wd.set_scratch(0, 0);
    // Scratch 1..3 hold the lamp-handshake snapshot of the last supervised
    // fault reset; leave them in place so later OTA reboots do not erase it.
    health::set_last_fault_words([wd.get_scratch(1), wd.get_scratch(2), wd.get_scratch(3)]);
    health::set_reset_reason(reset_reason);
    health::set_reboot_reason(sw_reason);

    logln!("garagelight version={}", garagelight_app::VERSION);
    logln!("reset_reason={}", reset_reason);
    logln!("reboot_reason={}", sw_reason.map_or("none", |r| r.as_str()));

    let wifi = core::hint::black_box(blobs::WIFI_FW).len();
    let bt = core::hint::black_box(blobs::BT_FW).len();
    let nvram = core::hint::black_box(blobs::NVRAM).len();
    let clm = core::hint::black_box(blobs::CLM).len();
    logln!(
        "blobs wifi={} bt={} nvram={} clm={} total={}",
        wifi,
        bt,
        nvram,
        clm,
        wifi + bt + nvram + clm
    );

    // Arm and feed the one shared timeout, so the armed timeout and the flash
    // feed cadence cannot drift apart.
    wd.start(update::WATCHDOG_TIMEOUT);
    update::init_watchdog(wd);
    // Core1 sampling is independent of radio bring-up; start it on the armed
    // watchdog, before the radio.
    sensors::spawn_core1(p.CORE1, p.PIN_16);
    spawner.spawn(watchdog_task().unwrap());

    // Control path first: the lamp owns GPIO28 on the high-priority executor and
    // shows the boot fault pattern before the radio comes up.
    let hi = highpri::start();
    lamp::spawn(hi, spawner, p.PIN_28);

    let radio = radio::init(
        spawner,
        RadioPeripherals {
            pwr: p.PIN_23,
            cs: p.PIN_25,
            dio: p.PIN_24,
            clk: p.PIN_29,
            pio: p.PIO0,
            dma_tx: p.DMA_CH0,
            dma_rx: p.DMA_CH1,
        },
    )
    .await;
    logln!("radio initialized");

    ble::spawn(spawner, radio.ble);
    logln!("ble control path started");

    // Bring up the onboard LED on the control path before WiFi starts, so the
    // control path's liveness never depends on the network.
    let mut control = radio.control;
    #[cfg(feature = "version-beacon")]
    {
        // Blink the running VERSION on the onboard LED: N short blinks then a
        // long gap. This is the physical evidence channel for OTA apply/revert
        // when no debug probe or device log is available.
        let n = garagelight_app::VERSION.max(1);
        for _ in 0..n {
            control.gpio_set(0, true).await;
            Timer::after(Duration::from_millis(150)).await;
            control.gpio_set(0, false).await;
            Timer::after(Duration::from_millis(350)).await;
        }
        Timer::after(Duration::from_millis(1500)).await;
    }
    #[cfg(not(feature = "version-beacon"))]
    {
        // No boot LED when the version beacon is disabled; the LED is reserved
        // for the OTA error code so a diagnostic build has an unambiguous signal.
        let _ = &mut control;
    }

    // Share the cyw43 control channel: the net supervisor owns the join/leave
    // path and the OTA task uses it to blink a failure code on the onboard LED.
    static CTRL: static_cell::StaticCell<garagelight_app::beacon::SharedControl> =
        static_cell::StaticCell::new();
    let ctrl: &'static garagelight_app::beacon::SharedControl =
        CTRL.init(embassy_sync::mutex::Mutex::new(control));

    // Network is best-effort and starts strictly after the control path. GL-8
    // (MQTT) and GL-10 (OTA) receive this handle and pass a copy to their tasks.
    let stack = net::spawn(spawner, ctrl, radio.net_device);
    logln!("net supervisor spawned");
    telemetry::spawn(spawner, stack);
    logln!("mqtt telemetry spawned");
    health::mark_boot_ready();

    let mut updater = update::Updater::new(p.FLASH);
    selftest::run(&mut updater).await;
    ota::spawn(spawner, stack, updater, ctrl);
    logln!("ota task spawned");
    ota::trigger();

    loop {
        Timer::after(Duration::from_secs(3600)).await;
    }
}

#[embassy_executor::task]
async fn watchdog_task() -> ! {
    let mut monitor = garagelight_core::HealthMonitor::new();
    let mut ticks: u8 = 0;
    loop {
        update::feed(update::WATCHDOG_TIMEOUT);
        ticks = ticks.wrapping_add(1);
        if ticks >= 10 {
            ticks = 0;
            let now_ms = Instant::now().as_millis();
            if let Some(reason) = monitor.evaluate(now_ms, health::snapshot()) {
                logln!("health_reboot reason={}", reason.as_str());
                update::reboot(reason);
            }
        }
        Timer::after(Duration::from_millis(100)).await;
    }
}
