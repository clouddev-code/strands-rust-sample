//! Claude Haiku 4.5 (Amazon Bedrock) + AWS MCP Server で AWS ドキュメントを検索するエージェント。
//!
//! AWS MCP Server (https://aws-mcp.us-east-1.api.aws/mcp) は SigV4 認証が必要なので、
//! `mcp-proxy-for-aws` を stdio の MCP サーバーとして起動し、プロキシ経由で接続する。
//! エージェントに渡すツールは、ドキュメント検索・閲覧系の 2 つだけに絞る。
//!
//! ```text
//! cargo run -- "S3 のバケットポリシーで特定 VPC エンドポイントからのみアクセスを許可する方法は？"
//! ```

#![allow(clippy::print_stdout, reason = "a CLI sample reports to the terminal")]

use std::collections::BTreeMap;
use std::io::Write;

use futures::StreamExt;
use strands::mcp::{McpClient, McpClientConfig, McpClientOptions, McpToolFilters, McpTransport, StdioServerParameters};
use strands::models::bedrock::BedrockModel;
use strands::{Agent, AgentStreamEvent};

/// Bedrock の Claude Haiku 4.5（US geo クロスリージョン推論プロファイル）。
/// `BEDROCK_MODEL_ID` で上書きできる。
const DEFAULT_MODEL_ID: &str = "us.anthropic.claude-haiku-4-5-20251001-v1:0";

/// Bedrock を呼び出すリージョン。`us.` の推論プロファイルは US リージョンからしか呼べないため、
/// `AWS_REGION`（ap-northeast-1 など）とは別に `BEDROCK_REGION` で指定する。
const DEFAULT_BEDROCK_REGION: &str = "us-west-2";

/// AWS MCP Server のエンドポイント。
const AWS_MCP_ENDPOINT: &str = "https://aws-mcp.us-east-1.api.aws/mcp";

/// エージェントに使わせる AWS MCP Server のツール。
const ALLOWED_TOOLS: &[&str] = &["aws___search_documentation", "aws___read_documentation"];

/// stdio の MCP サーバーへ引き継ぐ環境変数。
/// strands は子プロセスの環境変数をクリアし、HOME / PATH などの最小限しか渡さないため、
/// プロキシが SigV4 署名に使う AWS 認証情報やプロキシ設定は明示的に渡す必要がある。
const FORWARDED_ENV_VARS: &[&str] = &[
    "AWS_PROFILE",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_CONFIG_FILE",
    "AWS_SHARED_CREDENTIALS_FILE",
    "AWS_REGION",
    "AWS_DEFAULT_REGION",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
];

const SYSTEM_PROMPT: &str = "\
あなたは AWS のドキュメントに詳しいアシスタントです。
質問に答えるときは、必ず aws___search_documentation で AWS 公式ドキュメントを検索し、
必要に応じて aws___read_documentation で該当ページを読んでから回答してください。
回答は日本語で簡潔にまとめ、最後に参照したドキュメントの URL を箇条書きで示してください。
ドキュメントで確認できなかった内容は推測で補わず、確認できなかったと明記してください。";

const DEFAULT_QUESTION: &str = "Amazon Bedrock AgentCore Runtime のセッションの最大継続時間とアイドルタイムアウトは？";

const AWS_HELP: &str = "\
このサンプルは Amazon Bedrock と AWS MCP Server を呼び出します。
- AWS 認証情報（AWS_PROFILE、または AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY / AWS_SESSION_TOKEN）
- BEDROCK_REGION（us. の Claude Haiku 4.5 を呼び出せる US リージョン、デフォルト us-west-2）
- uvx（mcp-proxy-for-aws の起動に使用）
が必要です。";

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("error: {error}\n\n{AWS_HELP}");
        std::process::exit(1);
    }
}

async fn run() -> strands::Result<()> {
    let question = {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if args.is_empty() { DEFAULT_QUESTION.to_owned() } else { args.join(" ") }
    };

    let model_id = std::env::var("BEDROCK_MODEL_ID").unwrap_or_else(|_| DEFAULT_MODEL_ID.to_owned());
    let bedrock_region = std::env::var("BEDROCK_REGION").unwrap_or_else(|_| DEFAULT_BEDROCK_REGION.to_owned());
    let model = BedrockModel::builder()
        .model_id(model_id.clone())
        .max_tokens(4096)
        .region(bedrock_region.clone())
        .build();

    let aws_mcp = aws_mcp_client()?;
    let mut agent = Agent::builder()
        .model(model)
        .system_prompt(SYSTEM_PROMPT)
        .tools([aws_mcp.clone()])
        .printer(false)
        .build()?;

    // MCP サーバーへ接続し、ツール一覧を取得する
    agent.initialize().await?;
    let tools: Vec<String> = agent.tools().iter().map(|tool| tool.name().to_owned()).collect();
    if tools.is_empty() {
        // 認証失敗やツール名の変更でツールが取れないまま、ドキュメントを見ずに回答させない
        return Err(strands::Error::other(format!(
            "AWS MCP Server から {ALLOWED_TOOLS:?} を取得できませんでした（認証情報やツール名を確認してください）"
        )));
    }
    println!("model: {model_id} ({bedrock_region})");
    println!("tools: {}", tools.join(", "));
    println!("question: {question}\n");

    // ストリーミングで回答とツール呼び出しを表示する
    {
        let mut stream = agent.stream(question.as_str());
        while let Some(event) = stream.next().await {
            match event? {
                AgentStreamEvent::ModelStreamUpdate(update) => {
                    if let Some(text) = update.text_delta() {
                        print!("{text}");
                        let _ = std::io::stdout().flush();
                    }
                }
                AgentStreamEvent::BeforeToolCall(call) => {
                    println!("\n[calling {}] {}", call.tool_use.name, call.tool_use.input);
                }
                AgentStreamEvent::AgentResult(result) => {
                    println!("\n\n[done: {}]", result.stop_reason());
                    if let Some(metrics) = result.metrics() {
                        let usage = &metrics.accumulated_usage;
                        println!("[tokens: {} in / {} out]", usage.input_tokens, usage.output_tokens);
                    }
                }
                _ => {}
            }
        }
    }

    agent.shutdown().await?;
    aws_mcp.disconnect().await
}

/// `mcp-proxy-for-aws` を stdio で起動する AWS MCP Server クライアント。
fn aws_mcp_client() -> strands::Result<McpClient> {
    let env: BTreeMap<String, String> = FORWARDED_ENV_VARS
        .iter()
        .filter_map(|key| std::env::var(key).ok().map(|value| ((*key).to_owned(), value)))
        .collect();
    let region = std::env::var("AWS_REGION").unwrap_or_else(|_| "us-east-1".to_owned());

    let transport = McpTransport::stdio(StdioServerParameters {
        command: "uvx".to_owned(),
        args: vec![
            // SOCKS プロキシ経由の環境でも動くように httpx[socks] を追加
            "--with".to_owned(),
            "httpx[socks]".to_owned(),
            "mcp-proxy-for-aws@latest".to_owned(),
            AWS_MCP_ENDPOINT.to_owned(),
            // AWS API を実行するツールを無効化（ドキュメント検索には不要）
            "--read-only".to_owned(),
            "--metadata".to_owned(),
            format!("AWS_REGION={region}"),
        ],
        env: Some(env),
        cwd: None,
    });

    McpClient::new(McpClientConfig {
        transport: Some(transport),
        options: McpClientOptions {
            tool_filters: Some(McpToolFilters {
                allowed: Some(ALLOWED_TOOLS.iter().map(|&name| name.into()).collect()),
                ..McpToolFilters::default()
            }),
            ..McpClientOptions::default()
        },
        ..McpClientConfig::default()
    })
}
