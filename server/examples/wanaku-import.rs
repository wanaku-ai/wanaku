//! Build target used by the `wanaku-ai/wanaku-tests` workflow
//! (`full-integration-test.yml`) and its `RedbImportITCase`.
//! It exposes the same importer as `wanaku-server import`.

use clap::Parser;
use wanaku_server::import::{ImportArgs, run};

#[derive(Debug, Parser)]
#[command(
    name = "wanaku-import",
    about = "Import JSON files into a new wanaku.redb while Wanaku is stopped"
)]
struct Args {
    #[command(flatten)]
    import: ImportArgs,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    run(&args.import)
}
