//! Types a test pattern through InputInjector (macOS input check):
//! `xAbC dEf` with Shift held around the capitals, as a viewer's browser
//! sends it (Windows virtual-key codes).
fn main() {
    env_logger::init();
    let inj = lunaris_media::input::InputInjector::new().expect("injector");
    std::thread::sleep(std::time::Duration::from_millis(300));
    let key = |vk: u16, down: bool| {
        inj.keyboard_key(vk, down);
        std::thread::sleep(std::time::Duration::from_millis(
            std::env::var("GAP_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(30),
        ));
    };
    let tap = |vk: u16| {
        key(vk, true);
        key(vk, false);
    };
    let shifted = |vk: u16| {
        key(0xA0, true);
        tap(vk);
        key(0xA0, false);
    };
    tap(0x58); // x
    shifted(0x41); // A
    tap(0x42); // b
    shifted(0x43); // C
    tap(0x20);
    tap(0x44); // d
    shifted(0x45); // E
    tap(0x46); // f
}
