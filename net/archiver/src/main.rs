//! Environment variables (optional):
//!   ARCHIVER_API_URL  — API address (defaults to https://data.fit.ippolitov.me);
//!   ARCHIVER_DATASET  — archive for queries (defaults to scp-en).

mod api;
mod archive;

use std::{io::Write, process};

use tokio::io::{AsyncBufReadExt, BufReader, Lines, Stdin};

use api::{Api, Credit, Hit, Scenario, Session};
use archive::Dossier;

type Input = Lines<BufReader<Stdin>>;

// #[tokio::main(flavor = "multi_thread", worker_threads = 4)]
#[tokio::main(flavor = "current_thread")]
async fn main() {
    let api = Api::from_env().unwrap_or_else(|e| {
        eprintln!("Setup failed: {e}");
        process::exit(1);
    });

    let mut input = BufReader::new(tokio::io::stdin()).lines();

    let Some(mut scenario) = choose_scenario(&mut input).await else {
        return;
    };

    loop {
        let text = format!(
            "Commands: /mode, /quit\n\
            [mode: {}] Enter query > ",
            scenario.as_str()
        );
        let Some(line) = prompt(&mut input, &text).await else {
            break;
        };
        let query = line.trim();
        if query.is_empty() {
            break;
        }
        if query.starts_with("/") {
            match query {
                "/mode" => {
                    match choose_scenario(&mut input).await {
                        Some(chosen) => scenario = chosen,
                        None => break,
                    }
                    continue;
                },
                "/quit" | "/exit" => {
                    break;
                }
                _ => {
                    println!("Invalid command: {query}");
                    continue;
                }
            }
        }

        // New UUID for each search.
        let session = Session::new(scenario);

        println!("Searching...");
        let hits = match archive::find_documents(&api, &session, query).await {
            Ok(hits) if hits.is_empty() => {
                println!("Not found.");
                continue;
            }
            Ok(hits) => hits,
            Err(e) => {
                eprintln!("Search failed: {e}");
                continue;
            }
        };

        let Some(hit) = choose_hit(&mut input, &hits).await else {
            continue;
        };

        println!("Loading...");
        let dossier = archive::build_dossier(&api, &session, &hit.id).await;
        print_dossier(hit, &dossier, &session);
    }
}

async fn prompt(input: &mut Input, text: &str) -> Option<String> {
    print!("{text}");
    let _ = std::io::stdout().flush();
    input.next_line().await.ok().flatten()
}

async fn choose_scenario(input: &mut Input) -> Option<Scenario> {
    println!("Server mode:");
    println!("  1. normal  — no delays (default)");
    println!("  2. slow    — random delays up to 300 ms");
    println!("  3. partial — retry-errors 503/429 and slow responses");
    loop {
        let answer = prompt(input, "Mode (<Return> — normal) > ").await?;
        match answer.trim() {
            "" | "1" | "normal" => return Some(Scenario::Normal),
            "2" | "slow" => return Some(Scenario::Slow),
            "3" | "partial" => return Some(Scenario::Partial),
            _ => println!("Choose 1, 2 or 3."),
        }
    }
}

/// Show document search result and select one of the document
async fn choose_hit<'a>(input: &mut Input, hits: &'a [Hit]) -> Option<&'a Hit> {
    println!("\nSearch result:");
    for (i, hit) in hits.iter().enumerate() {
        println!("  {:>2}. {}  [{}]", i + 1, line(&hit.title), line(&hit.id));
    }

    loop {
        let answer = prompt(input, "Choose document number (or /return) > ").await?;
        let answer = answer.trim();
        if answer.is_empty() || answer.starts_with("/return") {
            return None;
        }
        match answer.parse::<usize>() {
            Ok(n) if (1..=hits.len()).contains(&n) => return Some(&hits[n - 1]),
            _ => println!("Enter number from 1 to {}.", hits.len()),
        }
    }
}

fn print_dossier(hit: &Hit, dossier: &Dossier, session: &Session) {
    let title = dossier
        .document
        .as_ref()
        .map_or(hit.title.as_str(), |d| d.title.as_str());
    println!("\n======== {} [{}] ========", line(title), line(&hit.id));

    match &dossier.document {
        Some(doc) => {
            println!("Language: {} | format: {}", line(&doc.language), line(&doc.text_format));
            if !doc.aliases.is_empty() {
                println!("Aliases: {}", join_lines(&doc.aliases));
            }
            if !doc.tags.is_empty() {
                println!("Tags: {}", join_lines(&doc.tags));
            }
            for section in &doc.sections {
                println!();
                if let Some(heading) = section.heading.as_deref().filter(|h| !h.trim().is_empty()) {
                    println!("## {}", line(heading));
                }
                println!("{}", text(&section.text));
            }
        }
        None => println!("(failed to retrieve full document)"),
    }

    println!("\n---- Related documents ({}) ----", dossier.cards.len());
    if dossier.cards.is_empty() {
        println!("  (no docs)");
    }
    for (i, card) in dossier.cards.iter().enumerate() {
        let by_ai = card.summary.as_ref().is_some_and(|s| s.kind == "ai");
        println!(
            "\n{}. {} [{}]{}",
            i + 1,
            line(&card.title),
            line(&card.id),
            if by_ai {
                "  (AI generated)"
            } else {
                ""
            }
        );
        println!("   {}", text(&card.excerpt).replace('\n', "\n   "));
        if !card.tags.is_empty() {
            let shown: Vec<String> = card.tags.iter().take(8).cloned().collect();
            let more = if card.tags.len() > shown.len() { ", …" } else { "" };
            println!("   Tags: {}{more}", join_lines(&shown));
        }
        println!(
            "   Source: {} | license {} | authors: {}",
            line(&card.source.url),
            line(&card.source.license),
            credits(&card.source.credits)
        );
    }

    if !dossier.errors.is_empty() {
        println!("\n---- Failed to retrieve ----");
        for e in &dossier.errors {
            println!("  * {}: {}", e.request, e.error);
        }
    }

    if let Some(doc) = &dossier.document {
        let source = &doc.source;
        println!("\n---- Source & license ----");
        println!("Authors:    {}", credits(&source.credits));
        println!("Source:  {}", line(&source.url));
        println!("License:  {} ({})", line(&source.license), line(&source.license_url));
        if let Some(changes) = &source.changes {
            println!("Changes: {}", text(changes));
        }
        for notice in &source.notices {
            println!("Notices: {}", text(notice));
        }
    }

    println!("\nSession: {}", session.id);
}

fn credits(credits: &[Credit]) -> String {
    if credits.is_empty() {
        return "not stated".to_string();
    }
    credits
        .iter()
        .map(|c| format!("{} ({})", line(&c.name), line(&c.role)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn join_lines(items: &[String]) -> String {
    items.iter().map(|s| line(s)).collect::<Vec<_>>().join(", ")
}

/// Parse oneline-respone from the server: replace escape-sequences with spaces.
fn line(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

/// Parse multiline-respone from the server: save `\n` and `\t`, replace evetyrhing else.
fn text(s: &str) -> String {
    s.chars()
        .filter(|&c| c != '\r')
        .map(|c| if c.is_control() && c != '\n' && c != '\t' { '?' } else { c })
        .collect()
}
