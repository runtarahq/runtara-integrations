// Copyright (C) 2026 SyncMyOrders Sp. z o.o.
// SPDX-License-Identifier: AGPL-3.0-or-later
//! `runtara-dev`: a connection type and its agent against the vendor, with
//! no server. See the crate's docs and `tools/dev/README.md`.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use runtara_dev::{Harness, Options, Tested, postgres::Postgres};

/// The container (and volume) the CLI keeps connections in.
const CONTAINER: &str = "runtara-integrations-dev-postgres";

#[derive(Parser)]
#[command(
    name = "runtara-dev",
    about = "A connection type and its agent, end to end, without a server"
)]
struct Cli {
    /// The components: runtara's and this repository's
    /// (`scripts/dev-components.sh` makes them here).
    #[arg(long, env = "RUNTARA_DEV_COMPONENTS")]
    components: Option<PathBuf>,
    /// A stand-in for a connection type's API, `type=url` (repeatable).
    #[arg(long = "stand-in")]
    stand_ins: Vec<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Saves a connection, its secrets sealed. Prints its id.
    Connect {
        /// The connection type (`stripe_api_key`).
        integration_id: String,
        #[arg(long, default_value = "dev")]
        title: String,
        /// A field that is no secret, `name=value` (repeatable).
        #[arg(long = "param")]
        params: Vec<String>,
        /// A secret field, read from an environment variable:
        /// `name=ENV_VAR` (repeatable). Never on the command line.
        #[arg(long = "secret")]
        secrets: Vec<String>,
    },
    /// Lists the connections saved.
    Connections,
    /// Runs an agent's capability on the runner, against the vendor.
    Call {
        agent: String,
        capability: String,
        /// The connection's id (`connect`, `connections`).
        #[arg(long)]
        connection: Option<String>,
        /// The capability's input, JSON.
        #[arg(long, default_value = "{}")]
        input: String,
    },
    /// Forgets every connection: removes the database and the seal key.
    Reset,
}

fn state_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.runtara-dev")
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let run = runtara_dev::run_binary();
    if !run.exists() {
        bail!(
            "missing {}: `cargo build -p runtara-run` in ../runtara, or set RUNTARA_EXECUTOR_RUN_BIN",
            run.display()
        );
    }
    // SAFETY: set before the runtime starts, while this is the only thread.
    unsafe { std::env::set_var("RUNTARA_EXECUTOR_RUN_BIN", &run) };
    tokio::runtime::Runtime::new()?.block_on(run_cli(cli))
}

async fn run_cli(cli: Cli) -> Result<()> {
    if let Command::Reset = cli.command {
        Postgres::remove(CONTAINER)?;
        let _ = std::fs::remove_file(state_dir().join("seal.key"));
        println!("removed the database and the seal key");
        return Ok(());
    }
    let components = cli
        .components
        .unwrap_or_else(|| state_dir().join("components"));
    if !components.is_dir() {
        bail!(
            "no components in {}: run scripts/dev-components.sh",
            components.display()
        );
    }
    let postgres = Postgres::kept(CONTAINER).await?;
    let harness = Harness::start(Options {
        database_url: postgres.url.clone(),
        seal_key: runtara_dev::seal_key(&state_dir().join("seal.key"))?,
        components,
        stand_ins: runtara_dev::stand_ins(cli.stand_ins.iter().map(String::as_str))?,
    })
    .await?;
    match cli.command {
        Command::Connect {
            integration_id,
            title,
            params,
            secrets,
        } => {
            let mut parameters = runtara_dev::parameters(params.iter().map(String::as_str))?;
            for secret in &secrets {
                let (field, variable) = secret
                    .split_once('=')
                    .with_context(|| format!("`{secret}` is not name=ENV_VAR"))?;
                let value =
                    std::env::var(variable).with_context(|| format!("{variable} is not set"))?;
                parameters[field] = serde_json::Value::String(value);
            }
            let id = harness.connect(&integration_id, &title, parameters).await?;
            println!("{id}");
        }
        Command::Connections => {
            for (id, title, integration_id) in harness.connections().await? {
                println!("{id}\t{integration_id}\t{title}");
            }
        }
        Command::Call {
            agent,
            capability,
            connection,
            input,
        } => {
            let input = serde_json::from_str(&input).context("--input is not JSON")?;
            match harness
                .call(&agent, &capability, input, connection.as_deref())
                .await
            {
                Tested::Returned(output) => {
                    println!("{}", serde_json::to_string_pretty(&output)?);
                }
                Tested::Failed { code, message } => bail!("{code}: {message}"),
            }
        }
        Command::Reset => unreachable!(),
    }
    Ok(())
}
