use std::{env, hint::black_box, process::ExitCode, time::Instant};

use resources::bench_support::{
    CleanToolJson, EvalStage, GuardrailAction, GuardrailRule, GuardrailStage, Message, PiiKind, PolicySpec,
    SqlConfig, ToolChoice, ToolDefinition, chat_input_tokens, check_sql, evaluate_text,
};
use serde::Serialize;

const CLEAN: &str = "Summarize last quarter's regional performance for the weekly planning meeting. \
    Compare visits and signups for the north and coast and call out any forecasts. \
    Use the same units across regions, round rates to one decimal place, and cite the data source.";
const REDACT: &str = "Follow up with planning@example.test about case TICKET-8421. \
    The sandbox payment used test card 4111 1111 1111 1111. Summarize the next steps for the team.";
const SYSTEM: &str = "Use governed facts for all figures. State the month and region for every comparison.";

const TOOLS: &str = r#"[
  {"name":"region_metrics","description":"Read monthly visits and signups for one region.",
   "parameters":{"type":"object","properties":{"region":{"type":"string"},"months":{"type":"array","items":{"type":"string"}}},
                 "required":["region"],"additionalProperties":false}},
  {"name":"list_regions","description":"List the supported regions by code and name.","parameters":{"type":"object"}}
]"#;
const MESSAGES: &str = r#"[
  {"role":"user","content":"Compare visits and signups in the north from July to August."},
  {"role":"assistant","content":"","tool_calls":[{"id":"call_north","name":"region_metrics",
   "arguments":"{\"region\":\"north\",\"months\":[\"July\",\"August\"],\"options\":{\"format\":\"summary\",\"label\":\"Northern \\u0050lains\"}}"}]},
  {"role":"tool","tool_call_id":"call_north","content":"July: 12040 visits, 301 signups. August: 13110 visits, 342 signups."},
  {"role":"assistant","content":"The north improved on both measures in August. Signups increased by 41."},
  {"role":"user","content":"Use the same format for the coast and summarize what changed."}
]"#;
const SQL: &str = r#"{
  "database_url":"env:BENCH_FACTS_URL","schema":"facts","max_rows":200,"timeout_ms":2000,
  "operations":[
    {"name":"regions","sql":"SELECT region, name FROM v_regions ORDER BY region"},
    {"name":"region_metrics",
     "sql":"WITH selected AS (SELECT region, month, visits, signups FROM v_region_metrics WHERE region = $1 AND month >= $2 AND is_forecast = $3) SELECT r.name, s.month, s.visits, s.signups FROM selected s JOIN v_regions r ON r.region = s.region ORDER BY s.month",
     "params":[{"name":"region","type":"text","required":true,"max_len":32},
               {"name":"first_month","type":"date","required":true},
               {"name":"is_forecast","type":"bool","required":true}]},
    {"name":"top_regions",
     "sql":"SELECT r.name, SUM(m.signups) AS total FROM v_regions r JOIN v_region_metrics m ON r.region = m.region GROUP BY r.name ORDER BY total DESC LIMIT $1",
     "params":[{"name":"limit","type":"int","required":true,"min":1,"max":50}]}
  ]
}"#;

fn policies() -> [PolicySpec; 3] {
    let policy = |id: &str, action, rules| {
        PolicySpec::new(
            id.into(),
            id.into(),
            GuardrailStage::Both,
            action,
            true,
            rules,
            None,
        )
    };
    [
        policy(
            "personal_data",
            GuardrailAction::Redact,
            vec![GuardrailRule::Pii {
                kinds: PiiKind::ALL.to_vec(),
            }],
        ),
        policy(
            "injection",
            GuardrailAction::Block,
            vec![GuardrailRule::PromptInjection],
        ),
        policy(
            "ticket",
            GuardrailAction::Redact,
            vec![GuardrailRule::Regex {
                name: "ticket".into(),
                pattern: r"\bTICKET-[0-9]{4,8}\b".into(),
                replacement: Some("[REDACTED:TICKET]".into()),
            }],
        ),
    ]
}

#[derive(Serialize)]
struct Measurement {
    name: &'static str,
    p50_ns: u128,
    p95_ns: u128,
    p99_ns: u128,
    mean_ns: f64,
    ops_per_sec: f64,
}

fn measure<T>(name: &'static str, iters: usize, mut run: impl FnMut() -> T) -> Measurement {
    for _ in 0..iters.min(200) {
        black_box(run());
    }
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let start = Instant::now();
        black_box(run());
        samples.push(start.elapsed().as_nanos());
    }
    samples.sort_unstable();
    let percentile = |percent: usize| samples[(iters * percent).div_ceil(100) - 1];
    let mean_ns = samples.iter().sum::<u128>() as f64 / iters as f64;
    Measurement {
        name,
        p50_ns: percentile(50),
        p95_ns: percentile(95),
        p99_ns: percentile(99),
        mean_ns,
        ops_per_sec: 1e9 / mean_ns.max(1.0),
    }
}

fn run(iters: usize) -> [Measurement; 6] {
    let prepared = policies();
    let messages: Vec<Message> = serde_json::from_str(MESSAGES).expect("benchmark conversation");
    let tools: Vec<ToolDefinition> = serde_json::from_str(TOOLS).expect("benchmark tool definitions");
    let choice = ToolChoice::Named {
        name: "region_metrics".into(),
    };
    let calls = &messages[1].tool_calls;
    let sql: SqlConfig = serde_json::from_str(SQL).expect("benchmark SQL config");
    let tool_json = CleanToolJson::new().expect("lazy pool for tool guardrails");

    assert!(evaluate_text(&prepared, EvalStage::Input, CLEAN).hits.is_empty());
    let outcome = evaluate_text(&prepared, EvalStage::Input, REDACT);
    assert!(!outcome.blocked && outcome.redacted && outcome.hits.len() == 3);
    assert_eq!(tool_json.evaluate(&prepared, calls), *calls);
    check_sql(&sql).expect("benchmark SQL must pass validation");

    [
        measure("guardrails_text_clean", iters, || {
            evaluate_text(black_box(&prepared), EvalStage::Input, black_box(CLEAN))
        }),
        measure("guardrails_text_redact", iters, || {
            evaluate_text(black_box(&prepared), EvalStage::Input, black_box(REDACT))
        }),
        measure("guardrails_tool_json", iters, || {
            tool_json.evaluate(black_box(&prepared), black_box(calls))
        }),
        measure("guardrails_compile_and_eval", iters, || {
            evaluate_text(black_box(&policies()), EvalStage::Input, black_box(CLEAN))
        }),
        measure("sql_statement_check", iters, || check_sql(black_box(&sql))),
        measure("accounting_chat_tokens", iters, || {
            chat_input_tokens(
                Some(black_box(SYSTEM)),
                black_box(&messages),
                black_box(&tools),
                Some(black_box(&choice)),
                None,
            )
        }),
    ]
}

fn options() -> Result<(usize, bool), String> {
    let mut args = env::args().skip(1);
    let mut iters = None;
    let mut quick = false;
    let mut json = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--bench" => {} // Cargo's harness flag.
            "--quick" => quick = true,
            "--json" => json = true,
            "--iters" => {
                iters = Some(
                    args.next()
                        .and_then(|n| n.parse::<usize>().ok())
                        .filter(|&n| n > 0)
                        .ok_or("--iters requires a positive integer")?,
                );
            }
            _ => return Err(format!("unknown argument {arg}")),
        }
    }
    Ok((iters.unwrap_or(if quick { 500 } else { 10_000 }), json))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let (iters, json) = match options() {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}\nUsage: hot_paths [--json] [--iters N | --quick]");
            return ExitCode::FAILURE;
        }
    };
    let results = run(iters);
    if json {
        println!(
            "{}",
            serde_json::json!({ "iterations": iters, "benchmarks": results })
        );
    } else {
        println!("{iters} measured iterations per benchmark");
        println!(
            "{:<30} {:>10} {:>10} {:>10} {:>10} {:>12}",
            "benchmark", "p50_ns", "p95_ns", "p99_ns", "mean_ns", "ops_per_sec"
        );
        for result in results {
            println!(
                "{:<30} {:>10} {:>10} {:>10} {:>10.1} {:>12.1}",
                result.name, result.p50_ns, result.p95_ns, result.p99_ns, result.mean_ns, result.ops_per_sec
            );
        }
    }
    ExitCode::SUCCESS
}
