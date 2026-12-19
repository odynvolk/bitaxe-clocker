use bitaxe_clocker::price_providers::PriceProviderFactory;
use reqwest::Client;
use std::{
    process::ExitCode,
    sync::atomic::{AtomicBool, Ordering},
    sync::Arc,
    time as std_time,
};
use tokio::{signal, time as tokio_time};

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        // A `main` returning `Result` is reported through `Debug`, never `Display`. For a
        // typed error that means dumping every nested variant - and for a config error,
        // the entire config file again as `raw: Some(...)`. Reporting here is what makes
        // `ConfigError`'s `#[error(...)]` messages actually reach the operator.
        Err(err) => {
            eprintln!("Error: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn process_device(
    client: &Client,
    bitaxe: &bitaxe_clocker::common::Bitaxe,
    current_price: f64,
    prices: &bitaxe_clocker::common::Prices,
) -> Result<(), bitaxe_clocker::bitaxe::BitaxeError> {
    if let Some(frequency) =
        bitaxe_clocker::bitaxe::frequency_to_switch_to(client, bitaxe, current_price, prices).await?
    {
        bitaxe_clocker::bitaxe::switch_frequency(client, bitaxe, frequency).await?;
    }
    Ok(())
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    // Installed first, on purpose: `tracing` events emitted before a subscriber is
    // installed are discarded rather than buffered, and `load_config` emits one.
    bitaxe_clocker::logger::init();

    let config = bitaxe_clocker::common::load_config()?;

    tracing::info!(devices = ?config.bitaxes, "Starting Bitaxe Clocker");

    // Atomic flag to track shutdown request, wrapped in Arc for sharing
    let shutdown_requested = Arc::new(AtomicBool::new(false));

    // Set up Ctrl-C signal handler
    let shutdown_clone = Arc::clone(&shutdown_requested);
    tokio::spawn(async move {
        if let Err(err) = signal::ctrl_c().await {
            tracing::error!(error = %err, "Failed to set up Ctrl-C handler");
        }
        shutdown_clone.store(true, Ordering::SeqCst);
        tracing::info!("Shutdown signal received");
    });

    let sleep_duration = config.sleep_duration()?;
    let client = Client::builder().timeout(std_time::Duration::from_secs(10)).build()?;
    let price_provider = PriceProviderFactory::create_provider(&config.price_provider, config.prices.default)?;

    loop {
        if shutdown_requested.load(Ordering::SeqCst) {
            tracing::info!("Shutting down...");
            break;
        }

        match price_provider.get_current_price(&client).await {
            Ok(current_price) => {
                for bitaxe in &config.bitaxes {
                    tracing::info!(host = %bitaxe.host, "Checking device");
                    if let Err(e) = process_device(&client, bitaxe, current_price, &config.prices).await {
                        tracing::error!(host = %bitaxe.host, error = %e, "Error processing device");
                    }
                }
            }
            // Devices cannot be evaluated without a price; skip the whole cycle.
            Err(e) => {
                tracing::error!(error = %e, "Failed to fetch electricity price, skipping this cycle");
            }
        }

        tracing::info!(minutes = config.check_interval, "Sleeping");
        tokio_time::sleep(sleep_duration).await;
    }

    tracing::info!("Goodbye!");
    Ok(())
}
