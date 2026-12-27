//! kire-init: PID 1 of a kire Linux container VM. See docs/linux-vm-design.md.

mod b64;
mod container;
mod json;
mod layer;
mod net;
mod sys;
mod tar;
mod unpack;
mod users;
mod vm;

use json::obj;
use std::time::Duration;

fn main() {
    if std::process::id() != 1 {
        eprintln!("kire-init: this is the init of a kire VM; it must run as PID 1");
        std::process::exit(1);
    }
    std::panic::set_hook(Box::new(|info| {
        vm::error(&vm::Fail::other(format!("init panicked: {}", info)));
        vm::shutdown();
    }));
    vm::early_setup();
    let ctl = match vm::find_port("kire.ctl", Duration::from_secs(10)) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("kire-init: {}", e);
            vm::shutdown();
        }
    };
    let reader = ctl.try_clone().expect("dup ctl");
    vm::set_ctl(ctl);
    let result = vm::read_config().and_then(|cfg| {
        vm::send(&obj(&[("t", "ready".into())]));
        match cfg.str_of("mode") {
            "unpack" => unpack::unpack(&cfg),
            "run" => container::container(&cfg, false, reader),
            "build" => container::container(&cfg, true, reader),
            m => Err(vm::Fail::other(format!("unknown mode {:?}", m))),
        }
    });
    if let Err(f) = result {
        vm::error(&f);
    }
    vm::shutdown();
}
