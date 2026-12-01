# aws-docs-agent

Strands Harness SDK for Rust（`strands` 0.1.0）で作った、AWS 公式ドキュメントを検索するエージェントのサンプル。

- モデル: Claude Haiku 4.5（Amazon Bedrock の US geo 推論プロファイル `us.anthropic.claude-haiku-4-5-20251001-v1:0`、呼び出しリージョンはデフォルト us-west-2）
- ツール: [AWS MCP Server](https://aws-mcp.us-east-1.api.aws/mcp) の `aws___search_documentation` と `aws___read_documentation` だけ

## 構成

```
Rust バイナリ (strands::Agent)
  ├─ BedrockModel ── Bedrock Converse API (Claude Haiku 4.5)
  └─ McpClient (stdio)
       └─ uvx mcp-proxy-for-aws ── SigV4 ──> https://aws-mcp.us-east-1.api.aws/mcp
```

AWS MCP Server は SigV4 認証が必要なので、`mcp-proxy-for-aws` を stdio の MCP サーバーとして起動し、それを経由して接続する（Claude Code の `aws-mcp` 設定と同じ起動引数）。

## 実装のポイント

| 項目 | 内容 |
|---|---|
| モデル指定 | `BedrockModel::builder().model_id(...).region(...)` を `Agent::builder().model(...)` に渡す。`us.` の推論プロファイルは US リージョンからしか呼べないため、Bedrock のリージョンは `AWS_REGION` とは別の `BEDROCK_REGION` で指定する |
| MCP 接続 | `McpTransport::stdio(StdioServerParameters { .. })` で `uvx mcp-proxy-for-aws@latest` を起動する |
| ツールの絞り込み | `McpToolFilters { allowed: Some(vec![...]) }` でドキュメント系 2 ツールだけにする。`--read-only` で AWS API を実行するツールも無効化する |
| 環境変数の引き継ぎ | strands は stdio の子プロセスの環境変数をクリアし、`HOME` / `PATH` / `SHELL` / `TERM` / `USER` / `LOGNAME` しか渡さない。そのため `AWS_PROFILE`、`AWS_ACCESS_KEY_ID` などの認証情報やプロキシ設定は `env` で明示的に渡している |
| 出力 | `agent.stream()` で回答のテキストとツール呼び出しを逐次表示する |

## 必要なもの

- Rust 1.96 以上（`rust-toolchain.toml` で 1.97 を指定）
- `uvx`（uv）
- AWS 認証情報
  - Bedrock で Claude Haiku 4.5 を呼び出す権限
  - AWS MCP Server を呼び出す権限

## 実行（fish）

```fish
cd ~/work/strands-rust/aws-docs-agent

# 認証情報を環境変数に設定する（SSO ヘルパーの出力、または AWS_PROFILE）
set -x AWS_ACCESS_KEY_ID ...
set -x AWS_SECRET_ACCESS_KEY ...
set -x AWS_SESSION_TOKEN ...
set -x AWS_REGION ap-northeast-1   # MCP プロキシの --metadata に使う
# set -x BEDROCK_REGION us-east-1  # Bedrock の呼び出しリージョン（省略時は us-west-2）

# デフォルトの質問で実行
cargo run

# 質問を指定して実行
cargo run -- "S3 バケットポリシーで特定の VPC エンドポイントからのみアクセスを許可する方法は？"
```

### 出力イメージ

```text
model: us.anthropic.claude-haiku-4-5-20251001-v1:0 (us-west-2)
tools: aws___search_documentation, aws___read_documentation
question: ...

[calling aws___search_documentation] {"search_phrase":"..."}
[calling aws___read_documentation] {"url":"https://docs.aws.amazon.com/..."}
（回答本文）

[done: end_turn]
[tokens: ... in / ... out]
```

## 環境変数

| 変数 | 用途 | デフォルト |
|---|---|---|
| `BEDROCK_MODEL_ID` | Bedrock のモデル ID | `us.anthropic.claude-haiku-4-5-20251001-v1:0` |
| `BEDROCK_REGION` | Bedrock の呼び出しリージョン（`us.` プロファイルを使うなら US リージョンにする） | `us-west-2` |
| `AWS_REGION` | `mcp-proxy-for-aws` の `--metadata AWS_REGION` に使う | `us-east-1` |
| `AWS_PROFILE` など | 認証情報。MCP プロキシにも引き継ぐ | - |

## トラブルシューティング

- `AWS MCP Server から ... を取得できませんでした` で終了する場合: ツールが 1 つも取れていない。MCP プロキシの認証に失敗している可能性が高い。`AWS_*` の環境変数が設定されているか確認する。プロキシのエラーは stderr にそのまま出る
- `AccessDeniedException` や `ValidationException` が出る場合: `BEDROCK_REGION` が US リージョンになっているか（`us.` プロファイルは US 以外から呼べない）、IAM で推論プロファイルとルーティング先の各 US リージョンのモデルが許可されているかを確認する
- `profile file credentials provider initialization error already taken` が出る場合: MCP プロキシ（Python / botocore）はプロファイルから認証情報を解決できたが、Rust の aws-config は同じプロファイル設定を解釈できなかった。最初の初期化エラーがキャッシュされ、2 回目以降はこのメッセージで本来のエラーが隠れる。認証情報を環境変数に展開すれば、デフォルトチェーンで最初に参照される環境変数プロバイダーが使われ、プロファイルは読まれない

  ```fish
  aws configure export-credentials --format env-no-export | while read -l line
      set -l kv (string split -m1 = $line)
      set -gx $kv[1] $kv[2]
  end
  ```
- 初回は `uvx` が `mcp-proxy-for-aws` をダウンロードするので、起動に時間がかかる
