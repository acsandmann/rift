use std::error::Error;

use rift_client::{EventKind, RiftMachClient};

fn main() -> Result<(), Box<dyn Error>> {
    let event = std::env::args().nth(1).as_deref().unwrap_or("*").parse::<EventKind>()?;
    let client = RiftMachClient::connect()?;
    let subscription = client.subscribe(event)?;

    eprintln!("Listening for Rift event '{event}'. Press Ctrl-C to stop.");
    loop {
        let event = subscription.recv_event()?;
        println!("{}", serde_json::to_string_pretty(&event)?);
    }
}
