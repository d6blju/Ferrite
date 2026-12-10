//! Lightweight Windows UI Automation semantic-tree helper (`fe-uia`).
//! On Windows RDP sessions or mock trees, prunes the UIA tree to short-ID controls (< 500 tokens).

use std::fs;
use std::path::PathBuf;

use clap::Parser;
use fe_win::{default_windows_dialog_tree, UiaNode, UiaSession};

#[derive(Debug, Parser)]
#[command(name = "fe-uia", about = "Ferrite UIA semantic-tree helper")]
struct Cli {
    /// Optional JSON file containing a UIA node tree
    #[arg(long)]
    mock_tree: Option<PathBuf>,

    /// Print pruned short-ID semantic tree
    #[arg(long)]
    dump: bool,

    /// Click element by short ID or name
    #[arg(long)]
    click: Option<String>,

    /// Type text into element (format: <id>=<text>)
    #[arg(long)]
    type_text: Option<String>,
}

fn main() {
    let cli = Cli::parse();
    let root: UiaNode = if let Some(path) = &cli.mock_tree {
        let raw = fs::read_to_string(path).expect("failed to read mock UIA tree");
        serde_json::from_str(&raw).expect("invalid UIA JSON")
    } else {
        default_windows_dialog_tree()
    };

    let mut sess = UiaSession::from_tree(&root);
    if let Some(spec) = &cli.type_text {
        let (target, val) = spec
            .split_once('=')
            .expect("--type-text requires <id>=<text>");
        println!("{}", sess.type_text(target, val).unwrap_or_else(|e| e));
    }
    if let Some(target) = &cli.click {
        println!("{}", sess.click(target).unwrap_or_else(|e| e));
    }
    if cli.dump || (cli.click.is_none() && cli.type_text.is_none()) {
        println!("{}", sess.dump());
    }
}
