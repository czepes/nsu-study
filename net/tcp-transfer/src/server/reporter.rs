use crate::{format_speed, format_size, server::*};

pub fn run_reporter(registry: &Registry, header: &str) {
    loop {
        update_entries(registry);
        let frame = render_frame(registry, header);

        if clearscreen::clear().is_err() {
            println!("{}", "=".repeat(60));
        }
        print!("{frame}");
        let _ = io::stdout().flush();

        std::thread::sleep(RENDER_PERIOD);
    }
}

fn update_entries(registry: &Registry) {
    let now = Instant::now();
    let mut entries = registry.lock();

    entries.retain(|_, e| match e.finished_at {
        Some(finished_at) => now.duration_since(finished_at) < FINISHED_TTL,
        None => true,
    });

    for entry in entries.values_mut() {
        if entry.outcome.is_some() {
            continue;
        }
        let interval = now.duration_since(entry.last_tick_time);
        if interval < SPEED_PERIOD {
            continue;
        }

        let total = entry.conn.bytes_received.load(Ordering::Relaxed);
        let elapsed = now.duration_since(entry.conn.started);
        let instant = (total - entry.last_tick_bytes) as f64 / interval.as_secs_f64();
        let average = total as f64 / elapsed.as_secs_f64();

        entry.speeds = speed_columns(&format_speed(instant), &format_speed(average));
        entry.last_tick_time = now;
        entry.last_tick_bytes = total;
    }
}

fn render_frame(registry: &Registry, header: &str) -> String {
    // let now = Instant::now();
    let mut entries = registry.lock();

    let mut frame = String::new();
    frame.push_str(header);
    frame.push('\n');
    frame.push_str(&format!(
        "Connetions: {conns}, active: {active}\n\n",
        conns = entries.len(),
        // active = entries.values().filter(|e| e.outcome.is_none()).count(),
        active = registry.active(),
    ));
    frame.push_str(&format!(
        "{:>3}  {:<21}  {:<64}  {:>13}  {:>13}  {}\n",
        "No", "Client", "Path", "Instant speed", "Average speed", "Status"
    ));
    if entries.is_empty() {
        frame.push_str("(no connections)\n");
    }

    for (id, entry) in entries.iter_mut() {
        let conn = &entry.conn;
        let received = conn.bytes_received.load(Ordering::Relaxed);

        let status = match &entry.outcome {
            None => "In progress".to_string(),
            Some(Outcome::Ok) => "Done".to_string(),
            Some(Outcome::Err(msg)) => format!("Err: {}", clean(msg)),
        };

        let progress = match conn.declared_size {
            Some(size) => progress_bar(received as usize, size as usize),
            None => NONE.to_string(),
        };

        let peer = fit(&conn.peer, 21);
        let filename = fit(&conn.filename, 64);
        frame.push_str(&format!(
            "{n:>3}  {peer:<21}  {filename:<64}  {}  {status}\n",
            entry.speeds,
            n = id + 1,
        ));
        match entry.outcome {
            None | Some(Outcome::Ok) => {
                frame.push_str( &format!(
                    "{n:>3}  {peer:<21}  {progress}\n",
                    n = "",
                    peer = "",
                ));
            }
            _ => {}
        }
    }

    frame
}

pub fn speed_columns(instant: &str, average: &str) -> String {
    format!("{instant:>13}  {average:>13}")
}

fn progress_bar(received: usize, declared: usize) -> String {
    const BAR_WIDTH: usize = 32;
    let progress = received as f64 / declared as f64;
    let percent = progress * 100.0;

    let filled_width = (progress * BAR_WIDTH as f64).round() as usize;
    let empty_width = if filled_width == BAR_WIDTH { 0 } else { BAR_WIDTH - filled_width - 1 };
    let filled = "=".repeat(filled_width);
    let cursor = if empty_width > 0 {"o"} else {""};
    let empty = " ".repeat(empty_width);

    format!("[{filled}{cursor}{empty}]  {percent:>4.1}%  {} / {}", format_size(received), format_size(declared))
}

fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

fn fit(s: &str, width: usize) -> String {
    let s = clean(s);
    if s.chars().count() <= width {
        return s;
    }
    let mut cut: String = s.chars().take(width - 1).collect();
    cut.push('…');
    cut
}

