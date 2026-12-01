// ============================================================================
// runner.rs — CLI command execution and dispatch
// Part of apfel-rs
// ============================================================================

use crate::backend::engine::{BackendEngine, GenerateRequest, StreamChunk};
use crate::cli::args::CliArgs;
use crate::cli::chat::run_chat_loop;
use crate::core::code_cropper::extract_code;
use crate::core::context::ContextStrategy;
use crate::core::error::ApfelExitCodes;
use crate::core::schema::SchemaParser;
use crate::core::stop_matcher::{StopMatchResult, StopSequenceMatcher};
use crate::mcp::client::MCPManager;
use crate::server::run_server;
use colored::Colorize;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Executes the apfel CLI with the configured backend engine.
pub async fn run_cli(args: CliArgs) -> i32 {
    let engine = crate::backend::create_engine_with_adapter(
        args.engine.as_deref(),
        args.model.as_deref(),
        args.adapter.as_deref(),
    );
    run_cli_with_engine(args, engine).await
}

/// Executes the apfel CLI with a specified backend engine.
pub async fn run_cli_with_engine(args: CliArgs, engine: Arc<dyn BackendEngine>) -> i32 {
    let sandbox = if args.apfs_sandbox {
        match crate::core::apfs::ApfsSandbox::begin(".") {
            Ok(sb) => Some(sb),
            Err(e) => {
                eprintln!(
                    "{}: Failed to initialize APFS sandbox: {}",
                    "Error".red().bold(),
                    e
                );
                return ApfelExitCodes::RUNTIME_ERROR;
            }
        }
    } else {
        None
    };

    let exit_code = run_cli_dispatch(args, engine).await;

    if let Some(mut sb) = sandbox {
        if exit_code == ApfelExitCodes::SUCCESS {
            sb.commit();
        } else {
            eprintln!(
                "{}: Non-zero exit code ({}), auto-reverting sandbox changes...",
                "APFS Sandbox".yellow().bold(),
                exit_code
            );
            let _ = sb.rollback();
        }
    }

    exit_code
}

async fn run_cli_dispatch(mut args: CliArgs, engine: Arc<dyn BackendEngine>) -> i32 {
    if args.no_color {
        colored::control::set_override(false);
    }

    // Validation: --adapter path must exist if specified
    if let Some(path) = &args.adapter {
        if !std::path::Path::new(path).exists() {
            eprintln!(
                "{}: adapter path not found: {}",
                "Usage error".red().bold(),
                path
            );
            return ApfelExitCodes::USAGE_ERROR;
        }
    }

    // Validation: --code conflict checks
    if args.code {
        if args.stream {
            eprintln!(
                "{}: --code cannot be used with --stream",
                "Usage error".red().bold()
            );
            return ApfelExitCodes::USAGE_ERROR;
        }
        if args.chat {
            eprintln!(
                "{}: --code cannot be used with --chat",
                "Usage error".red().bold()
            );
            return ApfelExitCodes::USAGE_ERROR;
        }
        if args.serve {
            eprintln!(
                "{}: --code cannot be used with --serve",
                "Usage error".red().bold()
            );
            return ApfelExitCodes::USAGE_ERROR;
        }
        if args.batch {
            eprintln!(
                "{}: --code cannot be used with --batch",
                "Usage error".red().bold()
            );
            return ApfelExitCodes::USAGE_ERROR;
        }
        if args.schema.is_some() {
            eprintln!(
                "{}: --code cannot be used with --schema",
                "Usage error".red().bold()
            );
            return ApfelExitCodes::USAGE_ERROR;
        }
        if args.count_tokens || args.model_info || args.benchmark {
            eprintln!(
                "{}: --code cannot be used with non-generating modes",
                "Usage error".red().bold()
            );
            return ApfelExitCodes::USAGE_ERROR;
        }
    }

    // Validation: --require-complete conflict checks
    if args.require_complete
        && (args.serve
            || args.model_info
            || args.count_tokens
            || args.benchmark
            || args.chat
            || args.batch)
    {
        eprintln!(
            "{}: --require-complete is only supported for prompt generation",
            "Usage error".red().bold()
        );
        return ApfelExitCodes::USAGE_ERROR;
    }

    // Validation: --batch conflict checks
    if args.batch {
        if args.stream {
            eprintln!(
                "{}: --batch cannot be used with --stream",
                "Usage error".red().bold()
            );
            return ApfelExitCodes::USAGE_ERROR;
        }
        if args.chat {
            eprintln!(
                "{}: --batch cannot be used with --chat",
                "Usage error".red().bold()
            );
            return ApfelExitCodes::USAGE_ERROR;
        }
        if args.serve {
            eprintln!(
                "{}: --batch cannot be used with --serve",
                "Usage error".red().bold()
            );
            return ApfelExitCodes::USAGE_ERROR;
        }
        if args.count_tokens || args.model_info || args.benchmark {
            eprintln!(
                "{}: --batch cannot be used with non-generating modes",
                "Usage error".red().bold()
            );
            return ApfelExitCodes::USAGE_ERROR;
        }
    }

    // Environmental fallback handling for non-generating / daemon modes (#496)
    if args.serve || args.model_info || args.benchmark {
        let mode_name = if args.serve {
            "--serve"
        } else if args.model_info {
            "--model-info"
        } else {
            "--benchmark"
        };

        if args.was_flag_explicit("-t", "--temperature") {
            eprintln!(
                "{}: --temperature cannot be used with {}",
                "Usage error".red().bold(),
                mode_name
            );
            return ApfelExitCodes::USAGE_ERROR;
        } else if args.temperature.is_some() && args.serve {
            eprintln!(
                "info: APFEL_TEMPERATURE set in environment is ignored in {} mode",
                mode_name
            );
        }

        if args.was_flag_explicit("", "--top-p") {
            eprintln!(
                "{}: --top-p cannot be used with {}",
                "Usage error".red().bold(),
                mode_name
            );
            return ApfelExitCodes::USAGE_ERROR;
        } else if args.top_p.is_some() && args.serve {
            eprintln!(
                "info: APFEL_TOP_P set in environment is ignored in {} mode",
                mode_name
            );
        }

        if args.was_flag_explicit("", "--max-tokens") {
            eprintln!(
                "{}: --max-tokens cannot be used with {}",
                "Usage error".red().bold(),
                mode_name
            );
            return ApfelExitCodes::USAGE_ERROR;
        } else if args.max_tokens.is_some() && args.serve {
            eprintln!(
                "info: APFEL_MAX_TOKENS set in environment is ignored in {} mode",
                mode_name
            );
        }

        if args.was_flag_explicit("", "--seed") {
            eprintln!(
                "{}: --seed cannot be used with {}",
                "Usage error".red().bold(),
                mode_name
            );
            return ApfelExitCodes::USAGE_ERROR;
        } else if args.seed.is_some() && args.serve {
            eprintln!(
                "info: APFEL_SEED set in environment is ignored in {} mode",
                mode_name
            );
        }

        if args.was_flag_explicit("-s", "--system") {
            eprintln!(
                "{}: --system cannot be used with {}",
                "Usage error".red().bold(),
                mode_name
            );
            return ApfelExitCodes::USAGE_ERROR;
        } else if args.system.is_some() && args.serve {
            eprintln!(
                "info: APFEL_SYSTEM_PROMPT set in environment is ignored in {} mode",
                mode_name
            );
        }
    }

    // Validation: stop sequences
    for s in &args.stop {
        if s.is_empty() {
            eprintln!(
                "{}: stop sequence cannot be empty",
                "Usage error".red().bold()
            );
            return ApfelExitCodes::USAGE_ERROR;
        }
    }

    // 0.05 Adaptive Power & Thermal Profiling
    if args.adaptive_power {
        let power = crate::core::thermal::PowerThermalMonitor::current_power_source();
        let thermal = crate::core::thermal::PowerThermalMonitor::current_thermal_state();
        let profile = crate::core::thermal::PowerThermalMonitor::resolve_optimal_profile();
        if !args.quiet {
            eprintln!(
                "{}: power={:?}, thermal={:?} -> profile={:?}, threads={}, ceiling={}",
                "Adaptive Power".cyan().bold(),
                power,
                thermal,
                profile,
                profile.worker_threads(),
                profile.context_token_ceiling()
            );
        }
        if args.max_tokens.is_none() {
            args.max_tokens = Some(profile.context_token_ceiling());
        }
    }

    // 0.06 Zero-Copy POSIX Shared Memory Server
    if let Some(shm_name) = &args.shm_server {
        return run_shm_server_mode(shm_name, engine).await;
    }

    // 0.07 Speculative Shadow Compiler Execution
    if let Some(cmd) = &args.shadow {
        return run_shadow_compiler_mode(cmd, engine).await;
    }

    // 0.08 Fault Trap & Micro-Agent Interception
    if let Some(cmd) = &args.trap_cmd {
        return run_fault_trap_mode(cmd, engine).await;
    }

    // 0. Completions Generator
    if let Some(shell_name) = &args.completions {
        return run_completions(shell_name);
    }

    // 0.1 Completions Auto-Installer
    if args.install_completions {
        return detect_shell_and_install_completions();
    }

    // 0.5 Batch Processing Mode
    if args.batch {
        return crate::cli::batch::run_batch_mode(args, engine).await;
    }

    // 1. Model Info Mode
    if args.model_info {
        return run_model_info(engine.as_ref());
    }

    // 2. Count Tokens Mode
    if args.count_tokens {
        return run_count_tokens(&args, engine.as_ref());
    }

    // 3. Benchmark Mode
    if args.benchmark {
        return run_benchmark(engine.as_ref()).await;
    }

    // 4. Server Mode
    if args.serve {
        return run_server_mode(args, engine).await;
    }

    // 5. Chat Mode
    if args.chat {
        let mcp_manager = match setup_mcp_manager(&args).await {
            Ok(m) => m,
            Err(code) => return code,
        };
        let strategy = ContextStrategy::from_str(&args.context_strategy).unwrap_or_default();
        match run_chat_loop(
            engine,
            args.system,
            args.permissive,
            strategy,
            args.schema,
            mcp_manager,
        )
        .await
        {
            Ok(_) => return ApfelExitCodes::SUCCESS,
            Err(e) => {
                eprintln!("{}: {}", "Error".red().bold(), e);
                return e.exit_code();
            }
        }
    }

    // 6. Generation (Single or Stream) Mode
    run_generation(args, engine).await
}

fn run_completions(shell_name: &str) -> i32 {
    use clap::CommandFactory;
    use clap_complete::Shell;

    let shell = match shell_name.to_lowercase().as_str() {
        "bash" => Shell::Bash,
        "zsh" => Shell::Zsh,
        "fish" => Shell::Fish,
        "powershell" => Shell::PowerShell,
        _ => {
            eprintln!(
                "Unsupported shell '{}'. Supported: bash, zsh, fish, powershell",
                shell_name
            );
            return ApfelExitCodes::USAGE_ERROR;
        }
    };

    let mut cmd = CliArgs::command();
    clap_complete::generate(shell, &mut cmd, "apfel", &mut io::stdout());
    ApfelExitCodes::SUCCESS
}

pub fn install_completions_for_shell(
    shell_name: &str,
    home: &std::path::Path,
) -> Result<(std::path::PathBuf, String), String> {
    use clap::CommandFactory;

    let (shell, target_file, hint) = match shell_name.to_lowercase().as_str() {
        "zsh" => {
            let comp_dir = home.join(".zsh").join("completions");
            let file = comp_dir.join("_apfel");
            (
                clap_complete::Shell::Zsh,
                file,
                "Installed zsh completions to ~/.zsh/completions/_apfel. Make sure ~/.zsh/completions is in your fpath, or restart your shell.",
            )
        }
        "bash" => {
            let comp_dir = home
                .join(".local")
                .join("share")
                .join("bash-completion")
                .join("completions");
            let file = comp_dir.join("apfel");
            (
                clap_complete::Shell::Bash,
                file,
                "Installed bash completions to ~/.local/share/bash-completion/completions/apfel. Restart your shell or run 'source ~/.bashrc'.",
            )
        }
        "fish" => {
            let comp_dir = home.join(".config").join("fish").join("completions");
            let file = comp_dir.join("apfel.fish");
            (
                clap_complete::Shell::Fish,
                file,
                "Installed fish completions to ~/.config/fish/completions/apfel.fish.",
            )
        }
        other => {
            return Err(format!(
                "Could not automatically detect a supported shell from '{}'. Supported: zsh, bash, fish.\nUse 'apfel --completions <shell>' to generate manually.",
                other
            ));
        }
    };

    if let Some(parent) = target_file.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create directory '{}': {}", parent.display(), e))?;
    }

    let mut buf = Vec::new();
    let mut cmd = CliArgs::command();
    clap_complete::generate(shell, &mut cmd, "apfel", &mut buf);

    std::fs::write(&target_file, buf).map_err(|e| {
        format!(
            "Failed to write completions to '{}': {}",
            target_file.display(),
            e
        )
    })?;

    Ok((target_file, hint.to_string()))
}

fn detect_shell_and_install_completions() -> i32 {
    let shell_path = std::env::var("SHELL").unwrap_or_default();
    let shell_name = std::path::Path::new(&shell_path)
        .file_name()
        .and_then(|f| f.to_str())
        .unwrap_or("");

    let home_str = match std::env::var("HOME") {
        Ok(h) if !h.is_empty() => h,
        _ => {
            eprintln!("Error: $HOME environment variable is not set.");
            return ApfelExitCodes::RUNTIME_ERROR;
        }
    };

    match install_completions_for_shell(shell_name, std::path::Path::new(&home_str)) {
        Ok((_path, hint)) => {
            println!("{}", hint.green());
            ApfelExitCodes::SUCCESS
        }
        Err(e) => {
            eprintln!("{}", e);
            ApfelExitCodes::USAGE_ERROR
        }
    }
}

fn run_model_info(engine: &dyn BackendEngine) -> i32 {
    let available = if engine.is_available() { "yes" } else { "no" };
    let languages = engine.supported_languages().join(", ");
    let context = engine.context_size();
    let measured_str = if engine.context_window_measured() {
        "(measured)"
    } else {
        "(assumed - model cold start)"
    };

    println!("apfel v{} — model info", env!("CARGO_PKG_VERSION"));
    println!("├ model:      {}", engine.model_name());
    println!("├ engine:     Neural Engine (Apple Silicon)");
    println!("├ on-device:  true (always)");
    println!("├ available:  {}", available);
    println!("├ context:    {} tokens {}", context, measured_str);
    if let Some(adapter) = engine.adapter_path() {
        println!("├ adapter:    {}", adapter);
    }
    println!("├ languages:  {}", languages);
    println!("└ framework:  {}", engine.framework_name());

    ApfelExitCodes::SUCCESS
}

pub fn extract_image_vision(path: &str) -> (String, String) {
    if let Ok(helper) = std::env::var("APFEL_VISION_HELPER") {
        if let Ok(output) = std::process::Command::new(helper).arg(path).output() {
            if output.status.success() {
                if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&output.stdout) {
                    let labels = json
                        .get("labels")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let ocr = json
                        .get("ocr")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    return (labels, ocr);
                }
            }
        }
    }
    (String::new(), String::new())
}

fn run_count_tokens(args: &CliArgs, engine: &dyn BackendEngine) -> i32 {
    let mut text_to_count = String::new();

    if let Some(prompt) = &args.prompt {
        text_to_count.push_str(prompt);
    }

    // Read attached files
    for file_path in &args.file {
        match fs::read_to_string(file_path) {
            Ok(content) => {
                if !text_to_count.is_empty() {
                    text_to_count.push('\n');
                }
                let kind = std::path::Path::new(file_path)
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("document");
                text_to_count.push_str(&crate::core::file_framing::frame_document(
                    file_path, &content, kind,
                ));
            }
            Err(e) => {
                eprintln!("Error reading file '{}': {}", file_path, e);
                return ApfelExitCodes::USAGE_ERROR;
            }
        }
    }

    // Read attached images
    for image_path in &args.image {
        if !std::path::Path::new(image_path).exists() {
            eprintln!("Error reading image file '{}': file not found", image_path);
            return ApfelExitCodes::USAGE_ERROR;
        }
        let (labels, ocr_text) = extract_image_vision(image_path);
        if !text_to_count.is_empty() {
            text_to_count.push('\n');
        }
        text_to_count.push_str(&crate::core::file_framing::frame_image(
            image_path, &labels, &ocr_text,
        ));
    }

    // Read stdin if pipe and prompt is empty
    if text_to_count.is_empty() && !io::stdin().is_terminal() {
        let mut stdin_buf = String::new();
        if let Ok(_) = io::stdin().read_to_string(&mut stdin_buf) {
            text_to_count = stdin_buf;
        }
    }

    let tokens = engine.count_tokens(&text_to_count);
    let budget = engine.context_size();

    if args.output == "json" {
        let json = serde_json::json!({
            "tokens": tokens,
            "context_size": budget,
            "within_budget": tokens <= budget,
            "approximate": false
        });
        println!("{}", serde_json::to_string_pretty(&json).unwrap());
    } else {
        println!("{} tokens (context limit: {})", tokens, budget);
    }

    if args.strict && tokens > budget {
        return ApfelExitCodes::CONTEXT_OVERFLOW;
    }

    ApfelExitCodes::SUCCESS
}

async fn run_benchmark(engine: &dyn BackendEngine) -> i32 {
    println!("{}", "Running apfel on-device benchmark...".bold().cyan());
    let prompt = "Explain the difference between compiled and interpreted programming languages in three paragraphs.";

    let req = GenerateRequest {
        prompt: prompt.to_string(),
        system_prompt: None,
        messages: None,
        temperature: Some(0.0),
        top_p: None,
        max_tokens: Some(512),
        permissive: false,
        seed: None,
        use_case: None,
    };

    let start = Instant::now();
    let mut rx = match engine.stream_generate(&req) {
        Ok(rx) => rx,
        Err(e) => {
            eprintln!("Benchmark failed: {}", e);
            return e.exit_code();
        }
    };

    let mut first_token_time = None;
    let mut total_chars = 0;
    let mut tokens_generated = 0;

    while let Some(chunk) = rx.recv().await {
        match chunk {
            StreamChunk::Delta(delta) => {
                if first_token_time.is_none() {
                    first_token_time = Some(start.elapsed());
                }
                total_chars += delta.len();
                tokens_generated += engine.count_tokens(&delta);
            }
            StreamChunk::Done { .. } => break,
            StreamChunk::Error(e) => {
                eprintln!("Benchmark error during generation: {}", e);
                return e.exit_code();
            }
        }
    }

    let total_time = start.elapsed();
    let ttft = first_token_time.unwrap_or(total_time);
    let gen_time = total_time.saturating_sub(ttft);
    let tokens_per_sec = if gen_time.as_secs_f64() > 0.0 {
        (tokens_generated as f64) / gen_time.as_secs_f64()
    } else {
        0.0
    };

    println!("\nBenchmark Results:");
    println!("├ Time to first token: {:.2?}", ttft);
    println!("├ Total generation time: {:.2?}", total_time);
    println!("├ Output tokens generated: ~{}", tokens_generated);
    println!("├ Throughput: {:.1} tokens/sec", tokens_per_sec);
    println!("└ Output characters: {}", total_chars);

    ApfelExitCodes::SUCCESS
}

fn print_trace_hud(
    ttft: Option<Duration>,
    total_time: Duration,
    prompt_tokens: usize,
    completion_tokens: usize,
    context_size: usize,
    start_rss: u64,
    finish_reason: &str,
) {
    let end_rss = crate::core::metrics::ApfelMetrics::resident_memory_bytes();
    let ttft_str = if let Some(t) = ttft {
        format!("{:.1}ms", t.as_secs_f64() * 1000.0)
    } else {
        "N/A".to_string()
    };

    let gen_time = if let Some(t) = ttft {
        total_time.saturating_sub(t)
    } else {
        total_time
    };

    let tok_per_sec = if gen_time.as_secs_f64() > 0.0 && completion_tokens > 0 {
        (completion_tokens as f64) / gen_time.as_secs_f64()
    } else {
        0.0
    };

    let thermal = crate::core::thermal::PowerThermalMonitor::current_thermal_state();
    let thermal_str = match thermal {
        crate::core::thermal::ThermalState::Nominal => "Nominal (Optimal)".green(),
        crate::core::thermal::ThermalState::Fair => "Fair (Minor Throttle)".yellow(),
        crate::core::thermal::ThermalState::Serious => "Serious (Thermal Throttled)".red(),
        crate::core::thermal::ThermalState::Critical => {
            "Critical (Emergency Low Power)".red().bold()
        }
    };

    let total_tokens = prompt_tokens + completion_tokens;
    let context_pct = if context_size > 0 {
        (total_tokens as f64 / context_size as f64) * 100.0
    } else {
        0.0
    };

    let rss_mb = (end_rss as f64) / (1024.0 * 1024.0);
    let rss_delta_kb = ((end_rss as i64) - (start_rss as i64)) / 1024;
    let rss_delta_str = if rss_delta_kb >= 0 {
        format!("+{}KB", rss_delta_kb)
    } else {
        format!("{}KB", rss_delta_kb)
    };

    let meter_slots = 20;
    let filled = ((tok_per_sec / 60.0).clamp(0.0, 1.0) * meter_slots as f64).round() as usize;
    let bar: String = "█".repeat(filled) + &"░".repeat(meter_slots - filled);

    eprintln!(
        "\n{}",
        "╭── apfel Performance Trace & Latency HUD ─────────────────────────────╮"
            .bold()
            .cyan()
    );
    eprintln!(
        "│ {:<28} {:>39} │",
        "Time to First Token (TTFT):",
        ttft_str.bold()
    );
    eprintln!(
        "│ {:<28} {:>39} │",
        "Total Latency:",
        format!("{:.2?}", total_time).bold()
    );
    eprintln!(
        "│ {:<28} {:>39} │",
        "Generation Throughput:",
        format!("[{}] {:.1} tok/s", bar, tok_per_sec).bold().green()
    );
    eprintln!(
        "│ {:<28} {:>39} │",
        "Token Allocation:",
        format!(
            "{} in + {} out = {} ({:.1}%)",
            prompt_tokens, completion_tokens, total_tokens, context_pct
        )
    );
    eprintln!(
        "│ {:<28} {:>39} │",
        "Process Resident RSS:",
        format!("{:.2} MB ({})", rss_mb, rss_delta_str)
    );
    eprintln!(
        "│ {:<28} {:>39} │",
        "Thread QoS Scheduling:",
        "QOS_CLASS_USER_INTERACTIVE".magenta()
    );
    eprintln!(
        "│ {:<28} {:>39} │",
        "Thermal State:",
        format!("{}", thermal_str)
    );
    eprintln!(
        "│ {:<28} {:>39} │",
        "Finish Reason:",
        finish_reason.yellow()
    );
    eprintln!("╰─────────────────────────────────────────────────────────────────────────╯");
}

async fn setup_mcp_manager(args: &CliArgs) -> Result<Option<Arc<MCPManager>>, i32> {
    let mut connections = Vec::new();

    if let Some(config_path) = &args.mcp_config {
        match MCPManager::load_config_file(config_path, 10).await {
            Ok(mgr) => connections.extend(mgr.into_connections()),
            Err(e) => {
                eprintln!("Failed to load MCP config '{}': {}", config_path, e);
                return Err(ApfelExitCodes::RUNTIME_ERROR);
            }
        }
    }

    if !args.mcp_servers.is_empty() {
        match MCPManager::load_servers(&args.mcp_servers, 10).await {
            Ok(mgr) => connections.extend(mgr.into_connections()),
            Err(e) => {
                eprintln!("Failed to initialize MCP servers: {}", e);
                return Err(ApfelExitCodes::RUNTIME_ERROR);
            }
        }
    }

    if connections.is_empty() {
        Ok(None)
    } else {
        Ok(Some(Arc::new(MCPManager::from_connections(connections))))
    }
}

async fn run_server_mode(args: CliArgs, engine: Arc<dyn BackendEngine>) -> i32 {
    let allowed_origins = if args.allowed_origins.is_empty() {
        vec![
            "http://127.0.0.1".to_string(),
            "http://localhost".to_string(),
            "http://[::1]".to_string(),
        ]
    } else {
        args.allowed_origins.clone()
    };

    let mcp_manager = match setup_mcp_manager(&args).await {
        Ok(m) => m,
        Err(code) => return code,
    };

    if let Err(e) = run_server(
        &args.host,
        args.port,
        args.token,
        allowed_origins,
        args.footgun,
        engine,
        mcp_manager,
    )
    .await
    {
        eprintln!("Server error: {}", e);
        return ApfelExitCodes::RUNTIME_ERROR;
    }

    ApfelExitCodes::SUCCESS
}
async fn run_generation(args: CliArgs, engine: Arc<dyn BackendEngine>) -> i32 {
    let mut prompt_text = String::new();

    if let Some(p) = &args.prompt {
        prompt_text.push_str(p);
    }

    // Process file and image attachments
    let mut framed_attachments = Vec::new();

    for file_path in &args.file {
        match fs::read_to_string(file_path) {
            Ok(content) => {
                let kind = std::path::Path::new(file_path)
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("document");
                let framed = crate::core::file_framing::frame_document(file_path, &content, kind);
                framed_attachments.push(framed);
            }
            Err(e) => {
                eprintln!("Error reading file '{}': {}", file_path, e);
                return ApfelExitCodes::USAGE_ERROR;
            }
        }
    }

    for image_path in &args.image {
        if !std::path::Path::new(image_path).exists() {
            eprintln!("Error reading image file '{}': file not found", image_path);
            return ApfelExitCodes::USAGE_ERROR;
        }
        let (labels, ocr_text) = extract_image_vision(image_path);
        let framed = crate::core::file_framing::frame_image(image_path, &labels, &ocr_text);
        framed_attachments.push(framed);
    }

    let attachments_text = framed_attachments.join("\n\n");

    // Read stdin if pipe
    if !io::stdin().is_terminal() {
        let mut stdin_buf = String::new();
        if let Ok(_) = io::stdin().read_to_string(&mut stdin_buf) {
            let stdin_trimmed = stdin_buf.trim();
            if !stdin_trimmed.is_empty() {
                if prompt_text.is_empty() {
                    prompt_text = stdin_trimmed.to_string();
                } else {
                    prompt_text = format!("{}\n\n{}", stdin_trimmed, prompt_text);
                }
            }
        }
    }

    // Read messages file or stdin if specified
    let mut messages = if let Some(msg_path) = &args.messages {
        let content = if msg_path == "-" {
            let mut buf = String::new();
            if let Err(e) = io::stdin().read_to_string(&mut buf) {
                eprintln!("Error reading messages from stdin: {}", e);
                return ApfelExitCodes::USAGE_ERROR;
            }
            buf
        } else {
            match fs::read_to_string(msg_path) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("Error reading messages file '{}': {}", msg_path, e);
                    return ApfelExitCodes::USAGE_ERROR;
                }
            }
        };
        match crate::core::messages_input::MessagesInput::decode(&content) {
            Ok(m) => Some(m),
            Err(e) => {
                eprintln!("Messages error: {}", e);
                return ApfelExitCodes::USAGE_ERROR;
            }
        }
    } else {
        None
    };

    if !attachments_text.is_empty() {
        if let Some(ref mut msgs) = messages {
            let insert_idx = if !msgs.is_empty() && msgs[0].role == "system" {
                1
            } else {
                0
            };
            msgs.insert(
                insert_idx,
                crate::core::models::OpenAIMessage::user(&attachments_text),
            );
        } else if prompt_text.is_empty() {
            prompt_text = attachments_text;
        } else {
            prompt_text = format!("{}\n\n{}", attachments_text, prompt_text);
        }
    }

    if prompt_text.trim().is_empty() && messages.is_none() {
        eprintln!("No prompt provided. Run 'apfel --help' for usage.");
        return ApfelExitCodes::USAGE_ERROR;
    }

    // Validate schema if provided
    let mut system_instructions = args.system.clone().unwrap_or_default();
    if args.code {
        if !system_instructions.is_empty() {
            system_instructions.push_str("\n\n");
        }
        system_instructions.push_str(
            "Output only the requested code. Do not include markdown code fences, backticks, or any conversational prose or explanations.",
        );
    }

    let schema_ir = if let Some(schema_arg) = &args.schema {
        let schema_content = match fs::read_to_string(schema_arg) {
            Ok(content) => content,
            Err(_) => schema_arg.clone(),
        };

        match SchemaParser::parse(&schema_content, "OutputSchema") {
            Ok(ir) => {
                let schema_prompt = format!(
                    "You must respond ONLY with valid JSON conforming to this schema:\n{}",
                    schema_content
                );
                if !system_instructions.is_empty() {
                    system_instructions.push_str("\n\n");
                }
                system_instructions.push_str(&schema_prompt);
                Some(ir)
            }
            Err(e) => {
                eprintln!("Schema validation error: {}", e);
                return ApfelExitCodes::USAGE_ERROR;
            }
        }
    } else {
        None
    };

    // Setup MCP servers if provided
    let mcp_manager = match setup_mcp_manager(&args).await {
        Ok(m) => m,
        Err(code) => return code,
    };

    // Apply Apfel Guard PII/secret scrubbing proxy if requested
    let (prompt_text, guard) = if args.guard {
        let g = crate::core::guard::ApfelGuard::new();
        let (scrubbed, count) = g.sanitize(&prompt_text);
        if count > 0 && !args.quiet {
            eprintln!(
                "{}: Scrubbed {} sensitive tokens/PII from input stream",
                "Apfel Guard".green().bold(),
                count
            );
        }
        (scrubbed, Some(g))
    } else {
        (prompt_text, None)
    };

    let should_stream = !args.code
        && args.schema.is_none()
        && (args.stream || io::stdout().is_terminal())
        && !args.no_stream
        && guard.is_none();

    let req = GenerateRequest {
        prompt: prompt_text.clone(),
        system_prompt: if system_instructions.is_empty() {
            None
        } else {
            Some(system_instructions.clone())
        },
        messages: messages.clone(),
        temperature: args.temperature,
        top_p: args.top_p,
        max_tokens: args.max_tokens,
        permissive: args.permissive,
        seed: args.seed,
        use_case: None,
    };

    if should_stream && mcp_manager.is_none() {
        let start_rss = crate::core::metrics::ApfelMetrics::resident_memory_bytes();
        let trace_start = Instant::now();
        let prompt_tokens = engine.count_tokens(&prompt_text);
        let mut stream_output_tokens = 0usize;
        let mut first_token_time = None;

        let mut rx = match engine.stream_generate(&req) {
            Ok(rx) => rx,
            Err(e) => {
                eprintln!("{}: {}", "Error".red().bold(), e);
                return e.exit_code();
            }
        };

        let mut stop_matcher = match StopSequenceMatcher::new(&args.stop) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("{}: {}", "Error".red().bold(), e);
                return e.exit_code();
            }
        };

        let mut matched_stop = false;
        let mut final_finish_reason = "stop".to_string();

        while let Some(chunk) = rx.recv().await {
            match chunk {
                StreamChunk::Delta(delta) => {
                    if first_token_time.is_none() && !delta.is_empty() {
                        first_token_time = Some(trace_start.elapsed());
                    }
                    stream_output_tokens += engine.count_tokens(&delta);
                    match stop_matcher.feed(&delta) {
                        StopMatchResult::Emit(s) => {
                            print!("{}", s);
                            let _ = io::stdout().flush();
                        }
                        StopMatchResult::Holding => {}
                        StopMatchResult::Matched { emitted, .. } => {
                            print!("{}", emitted);
                            let _ = io::stdout().flush();
                            matched_stop = true;
                            final_finish_reason = "stop".to_string();
                            break;
                        }
                    }
                }
                StreamChunk::Done { finish_reason } => {
                    let flushed = stop_matcher.flush();
                    if !flushed.is_empty() {
                        print!("{}", flushed);
                        let _ = io::stdout().flush();
                    }
                    if !matched_stop {
                        final_finish_reason = finish_reason;
                    }
                    println!();
                    break;
                }
                StreamChunk::Error(e) => {
                    eprintln!("\n{}: {}", "Stream error".red().bold(), e);
                    return e.exit_code();
                }
            }
        }

        if args.trace {
            print_trace_hud(
                first_token_time,
                trace_start.elapsed(),
                prompt_tokens,
                stream_output_tokens,
                engine.context_size(),
                start_rss,
                &final_finish_reason,
            );
        }

        if args.require_complete && final_finish_reason == "length" && !matched_stop {
            return ApfelExitCodes::INCOMPLETE_RESPONSE;
        }

        ApfelExitCodes::SUCCESS
    } else {
        let session_mgr = crate::backend::session::SessionManager::new(engine.clone(), mcp_manager);
        let config = crate::core::context::ContextConfig {
            strategy: ContextStrategy::from_str(&args.context_strategy).unwrap_or_default(),
            max_turns: args.max_turns,
            output_reserve: 512,
            permissive: args.permissive,
        };

        let mut active_messages = messages.unwrap_or_else(|| {
            let mut msgs = Vec::new();
            if !system_instructions.is_empty() {
                msgs.push(crate::core::models::OpenAIMessage::system(
                    &system_instructions,
                ));
            }
            msgs.push(crate::core::models::OpenAIMessage::user(&prompt_text));
            msgs
        });

        if args.messages.is_some() && !system_instructions.is_empty() {
            if let Some(sys_msg) = active_messages.iter_mut().find(|m| m.role == "system") {
                let current = sys_msg.text_content();
                *sys_msg = crate::core::models::OpenAIMessage::system(format!(
                    "{}\n\n{}",
                    current, system_instructions
                ));
            } else {
                active_messages.insert(
                    0,
                    crate::core::models::OpenAIMessage::system(&system_instructions),
                );
            }
        }

        let start_rss = crate::core::metrics::ApfelMetrics::resident_memory_bytes();
        let prompt_tokens = engine.count_tokens(&prompt_text);
        let t_start = Instant::now();
        let res = match session_mgr
            .process_messages(
                &active_messages,
                None,
                &config,
                args.temperature,
                args.top_p,
                args.max_tokens,
                args.seed,
            )
            .await
        {
            Ok(r) => r,
            Err(e) => {
                eprintln!("{}: {}", "Error".red().bold(), e);
                return e.exit_code();
            }
        };

        let mut content = res.content;
        let mut finish_reason = res.finish_reason;
        let mut all_tool_logs = res.tool_log;

        if let Some(ref g) = guard {
            content = g.de_anonymize(&content);
        }

        if let Some(schema) = &schema_ir {
            let max_retries = 2;
            let mut attempts = 0;
            let mut validation_err;

            loop {
                match SchemaParser::validate(schema, &content) {
                    Ok(_) => {
                        validation_err = None;
                        break;
                    }
                    Err(err) => {
                        validation_err = Some(err.clone());
                        if attempts >= max_retries {
                            break;
                        }
                        attempts += 1;
                        active_messages
                            .push(crate::core::models::OpenAIMessage::assistant(&content));
                        let repair_prompt = format!(
                            "Your previous response did not adhere to the required JSON schema. Error: {}.\nPlease respond ONLY with valid JSON conforming to the schema.",
                            err
                        );
                        active_messages
                            .push(crate::core::models::OpenAIMessage::user(&repair_prompt));

                        match session_mgr
                            .process_messages(
                                &active_messages,
                                None,
                                &config,
                                args.temperature,
                                args.top_p,
                                args.max_tokens,
                                args.seed,
                            )
                            .await
                        {
                            Ok(next_res) => {
                                content = next_res.content;
                                finish_reason = next_res.finish_reason;
                                all_tool_logs.extend(next_res.tool_log);
                            }
                            Err(e) => {
                                eprintln!("{}: {}", "Error".red().bold(), e);
                                return e.exit_code();
                            }
                        }
                    }
                }
            }

            if let Some(err) = validation_err {
                if args.require_complete {
                    if !args.quiet {
                        eprintln!("Schema validation failed after retries: {}", err);
                    }
                    return ApfelExitCodes::INCOMPLETE_RESPONSE;
                } else if !args.quiet {
                    eprintln!(
                        "{}: Model response did not conform to schema: {}",
                        "Warning".yellow().bold(),
                        err
                    );
                }
            }
        }

        // Apply stop sequence truncation if requested
        if !args.stop.is_empty() {
            let (truncated, matched_seq) = StopSequenceMatcher::truncate_text(&content, &args.stop);
            if matched_seq.is_some() {
                finish_reason = "stop".to_string();
            }
            content = truncated;
        }

        // Check require_complete
        if args.require_complete && finish_reason == "length" {
            // Suppress stdout for incomplete generation in non-streaming mode
            return ApfelExitCodes::INCOMPLETE_RESPONSE;
        }

        // Telemetry recording if requested
        if let Some(telemetry_path) = &args.telemetry {
            let record = serde_json::json!({
                "timestamp": chrono::Utc::now().to_rfc3339(),
                "duration_ms": t_start.elapsed().as_millis(),
                "finish_reason": finish_reason,
                "output_bytes": content.len(),
            });
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(telemetry_path)
            {
                let _ = writeln!(file, "{}", record);
            }
        }

        if args.trace {
            let comp_tokens = engine.count_tokens(&content);
            print_trace_hud(
                None,
                t_start.elapsed(),
                prompt_tokens,
                comp_tokens,
                engine.context_size(),
                start_rss,
                &finish_reason,
            );
        }

        if args.code {
            match extract_code(&content) {
                Ok(extracted) => {
                    if args.output == "json" {
                        let json = serde_json::json!({
                            "content": extracted.content.trim_end_matches('\n'),
                            "language": extracted.language,
                            "finish_reason": finish_reason,
                            "tools_executed": all_tool_logs
                        });
                        println!("{}", serde_json::to_string_pretty(&json).unwrap());
                    } else {
                        print!("{}", extracted.content);
                    }
                    ApfelExitCodes::SUCCESS
                }
                Err(e) => {
                    if args.output == "json" {
                        let json = serde_json::json!({
                            "content": "",
                            "language": null,
                            "finish_reason": finish_reason,
                            "error": e.to_string(),
                            "tools_executed": all_tool_logs
                        });
                        println!("{}", serde_json::to_string_pretty(&json).unwrap());
                    } else if !args.quiet {
                        eprintln!("{}: {}", "Error".red().bold(), e);
                    }
                    e.exit_code()
                }
            }
        } else if args.output == "json" {
            let json = serde_json::json!({
                "content": content,
                "finish_reason": finish_reason,
                "tools_executed": all_tool_logs
            });
            println!("{}", serde_json::to_string_pretty(&json).unwrap());
            ApfelExitCodes::SUCCESS
        } else {
            println!("{}", content);
            ApfelExitCodes::SUCCESS
        }
    }
}

async fn run_shm_server_mode(shm_name: &str, engine: Arc<dyn BackendEngine>) -> i32 {
    let req_shm_name = if shm_name.ends_with("_req") || shm_name.ends_with("_res") {
        shm_name.to_string()
    } else {
        format!("{}_req", shm_name)
    };
    let res_shm_name = if shm_name.ends_with("_req") {
        format!("{}_res", shm_name.trim_end_matches("_req"))
    } else if shm_name.ends_with("_res") {
        shm_name.to_string()
    } else {
        format!("{}_res", shm_name)
    };

    let req_shm = match crate::core::shm::ShmBuffer::create(&req_shm_name, 64 * 1024) {
        Ok(b) => b,
        Err(e) => {
            eprintln!(
                "{}: Failed to initialize request shared memory buffer '{}': {}",
                "SHM Error".red().bold(),
                req_shm_name,
                e
            );
            return ApfelExitCodes::RUNTIME_ERROR;
        }
    };
    let res_shm = match crate::core::shm::ShmBuffer::create(&res_shm_name, 64 * 1024) {
        Ok(b) => b,
        Err(e) => {
            eprintln!(
                "{}: Failed to initialize response shared memory buffer '{}': {}",
                "SHM Error".red().bold(),
                res_shm_name,
                e
            );
            return ApfelExitCodes::RUNTIME_ERROR;
        }
    };

    println!("apfel-shm server listening on request segment '{}' and response segment '{}' (capacity 64KB)", req_shm_name, res_shm_name);
    println!("Waiting for zero-copy client requests (Ctrl+C to stop)...");

    let mut last_seq = 0;
    let mut idle_spins = 0usize;
    loop {
        let seq = req_shm.sequence();
        if seq > last_seq {
            idle_spins = 0;
            let payload = req_shm.read_payload();
            if !payload.is_empty() {
                let prompt = String::from_utf8_lossy(payload).to_string();
                let req = GenerateRequest {
                    prompt,
                    system_prompt: None,
                    messages: None,
                    temperature: Some(0.0),
                    top_p: None,
                    max_tokens: Some(1024),
                    permissive: false,
                    seed: None,
                    use_case: None,
                };
                match engine.generate(&req) {
                    Ok(res) => {
                        let _ = res_shm.write_payload(res.content.as_bytes());
                        last_seq = seq;
                    }
                    Err(e) => {
                        let err_msg = format!("Error: {}", e);
                        let _ = res_shm.write_payload(err_msg.as_bytes());
                        last_seq = seq;
                    }
                }
            }
        } else {
            idle_spins = idle_spins.saturating_add(1);
            if idle_spins < 64 {
                std::hint::spin_loop();
            } else if idle_spins < 128 {
                tokio::task::yield_now().await;
            } else {
                tokio::time::sleep(tokio::time::Duration::from_millis(1)).await;
            }
        }
    }
}

async fn run_shadow_compiler_mode(cmd: &str, engine: Arc<dyn BackendEngine>) -> i32 {
    println!(
        "{}",
        format!("Starting speculative shadow compiler: {}", cmd)
            .cyan()
            .bold()
    );
    let shadow = crate::core::shadow_compiler::ShadowCompiler::new();
    match shadow
        .execute_and_shadow_with_engine(cmd, None, Some(engine))
        .await
    {
        Ok(exit_code) => {
            let faults = shadow.get_faults().await;
            let fixes = shadow.get_fixes().await;
            if faults.is_empty() && exit_code == 0 {
                println!(
                    "{}",
                    "Compilation completed cleanly with zero diagnostics."
                        .green()
                        .bold()
                );
                ApfelExitCodes::SUCCESS
            } else {
                println!(
                    "{}",
                    format!("Captured {} compiler diagnostic(s) during build. Synthesized {} speculative fix candidates:", faults.len(), fixes.len())
                        .yellow()
                        .bold()
                );
                for fix in &fixes {
                    println!("\n----------------------------------------");
                    println!(
                        "{}: {:?}",
                        "Fault Category".red().bold(),
                        fix.fault.category
                    );
                    if let Some(target) = &fix.fault.target_file {
                        println!(
                            "Target: {}:{}:{}",
                            target.display(),
                            fix.fault.line_number.unwrap_or(0),
                            fix.fault.column_number.unwrap_or(0)
                        );
                    }
                    if let Some(patch) = &fix.candidate_patch {
                        println!("{}", "Speculative Fix Proposal:".green().bold());
                        println!("{}", patch);
                    }
                }
                if exit_code != 0 {
                    exit_code
                } else {
                    ApfelExitCodes::SUCCESS
                }
            }
        }
        Err(e) => {
            eprintln!("{}: {}", "Shadow compiler execution error".red().bold(), e);
            ApfelExitCodes::RUNTIME_ERROR
        }
    }
}

async fn run_fault_trap_mode(cmd: &str, engine: Arc<dyn BackendEngine>) -> i32 {
    println!(
        "{}",
        format!("Executing under kernel/process fault trap: {}", cmd)
            .cyan()
            .bold()
    );
    let output = match std::process::Command::new("sh").arg("-c").arg(cmd).output() {
        Ok(out) => out,
        Err(e) => {
            eprintln!(
                "{}: Failed to spawn command: {}",
                "Fault Trap Error".red().bold(),
                e
            );
            return ApfelExitCodes::RUNTIME_ERROR;
        }
    };

    let exit_code = output.status.code().unwrap_or(1);
    let stdout = String::from_utf8_lossy(&output.stdout);

    if exit_code == 0 {
        print!("{}", stdout);
        return ApfelExitCodes::SUCCESS;
    }

    println!(
        "{}",
        format!("Trapped non-zero exit code ({})", exit_code)
            .red()
            .bold()
    );
    let fault = match crate::core::fault_trap::TrappedFault::from_output(&output) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("{}: {}", "Failed to parse trapped fault".red().bold(), e);
            return exit_code;
        }
    };
    println!("Trapped Fault Category: {:?}", fault.category);
    if let Some(file) = &fault.target_file {
        println!(
            "Fault Location: {}:{}:{}",
            file.display(),
            fault.line_number.unwrap_or(0),
            fault.column_number.unwrap_or(0)
        );
    }
    println!("\nGenerating automated micro-agent healing patch via on-device engine...\n");

    let repair_prompt = fault.to_micro_agent_prompt();
    let req = GenerateRequest {
        prompt: repair_prompt,
        system_prompt: Some("You are an autonomous micro-agent repair assistant. Provide a concise, targeted code fix.".to_string()),
        messages: None,
        temperature: Some(0.1),
        top_p: None,
        max_tokens: Some(1024),
        permissive: false,
        seed: None,
        use_case: None,
    };

    match engine.generate(&req) {
        Ok(res) => {
            println!("{}", "Micro-Agent Proposed Patch:".green().bold());
            println!("{}", res.content);
            exit_code
        }
        Err(e) => {
            eprintln!("{}: {}", "Engine repair generation failed".red().bold(), e);
            exit_code
        }
    }
}
