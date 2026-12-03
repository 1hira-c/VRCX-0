# VRCX-0 開発ガイド

## プロジェクトと技術スタック

- VRCX-0 は VRChat のフレンド、フィード、履歴などを管理するデスクトップアプリ。このフォークの `web-haos` ブランチでは、同じ React UI を Rust の HTTP サーバーで動かし、Home Assistant OS（HAOS）の Ingress からも利用できる。Web/HAOS は実験版で、不具合の報告先はフォーク。 [プロジェクト概要](README.ja-JP.md)・[Web 版の仕様](docs/web.md)
- Node.js 24.10.0 以上、npm 11.5.0 以上を使う。`.npmrc` は `engine-strict=true`。フロントエンドのロック版は React 19.3.1、TypeScript 7.0.2、Vite 8.3.8、TanStack Query 5.108.1、Zustand 5.1.0、Tailwind CSS 4.3.5、Vitest 5.1.1。 [package.json](package.json)・[package-lock.json](package-lock.json)
- Rust は edition 2021、rustup の stable を使う。Web の開発手順は Rust 1.99 以上を指定している。Rust 側のロック版は Tauri 2.12.7、Axum 0.8.9、Tokio 1.54.1、rusqlite 0.42.0（SQLite 同梱）。 [Cargo ワークスペース](Cargo.toml)・[Cargo.lock](Cargo.lock)

## ディレクトリの責務

- `src/app/` は起動・ルーティング、`src/features/` は機能別の画面とフック、`src/components/` と `src/ui/` は共通 UI。`src/domain/` と `src/shared/` は上位の画面に依存しない型・ロジック、`src/localization/` は翻訳と用語集。
- `src/repositories/` はデータやコマンドへのアクセス、`src/services/` は処理の連携、`src/state/` はストア。`src/platform/tauri/` と `src/platform/web/` がネイティブ IPC と HTTP・SSE の違いを吸収する。
- `src-tauri/` はデスクトップの設定・起動・IPC コマンド。`crates/contracts/` は共有契約、`crates/application*/` はユースケースとポート、`crates/composition/` は実装の組み立て。`crates/persistence/` は SQLite、`crates/vrchat-client/` は VRChat 通信を担う。
- `crates/runtime-host-desktop/` のデータサービスを Web でも再利用する。`crates/web/` はブラウザー向けホスト、`crates/headless/` はヘッドレス実行、`crates/logger/` は独立したフィード記録用バイナリ。
- ルートの `Dockerfile`・`compose.yaml` と `deploy/` は Web コンテナ、`repository.yaml` と `home-assistant/vrcx-0/` は HAOS アドオン。`docs/` は Web と端末連携の設計、`guides/` は機能別の利用手順、`scripts/` と `.github/workflows/` は生成・検証・配布を扱う。

## ルートで実行するコマンド

- **セットアップ**　`npm ci`。デスクトップをビルドする場合、Windows では Visual Studio Build Tools の「C++ によるデスクトップ開発」、Linux では WebKitGTK 4.1 などが必要。 [Linux CI の依存パッケージ](.github/actions/setup-linux-tauri/action.yml)
- **デスクトップ**　開発起動は `npm run tauri:dev`、フロントエンドのビルドは `npm run build`、署名・バンドルを省くローカルリリースビルドは `npm run tauri:build -- --no-sign --no-bundle`。
- **Web**　`npm run build:web` の後、Bash では `cargo +stable run --locked -p vrcx-0-web -- --data-dir "$PWD/.vrcx-web-data"`。ブラウザーで `http://127.0.0.1:8080/` を開く。UI の開発時は Rust サーバーを起動したまま別のターミナルで `npm run dev:web` を実行する。Vite はポート 9000 の `/api` と `/healthz` を 8080 に転送する。 [Vite 設定](vite.config.mts)
- **Docker**　`docker compose up --build -d` で起動し、`docker compose logs vrcx` で初回の Web アクセストークンを確認する。疎通確認は `curl -fsS http://127.0.0.1:8080/healthz`。外部からの接続には HAOS Ingress または TLS リバースプロキシを使い、生の HTTP をインターネットに公開しない。 [Compose 設定](compose.yaml)・[Web 運用手順](docs/web.md)
- **フロントエンドの検査**　`npm run format:check`、`npm run lint`、`npm run typecheck`、`npm test`。個別テストの例は `npm test -- src/platform/web/client.test.ts`。
- **Rust の検査**　`npm run rust:fmt:check`、`npm run rust:clippy:ci`、`npm run rust:test:ci`。最後のコマンドは Tauri 本体を除く。Web 単体は `cargo +stable test --locked -p vrcx-0-web`。Tauri の依存とフロントエンドのビルドが揃った環境では `cargo +stable test --locked -p vrcx-0 --test backend_architecture` で層の境界を検査する。 [CI 定義](.github/workflows/ci.yml)

## 変更時の規約と禁止事項

- TypeScript は strict、`@/` は `src/`。コンポーネントは `LoginPage.tsx`、フックは `useLoginAutoLogin.ts` のように命名し、テストは隣に `*.test.ts` または `*.test.tsx` として置く。Oxfmt は 4 スペース・シングルクォート・セミコロンあり。Oxlint は明示的な `any` と循環 import を禁止する。 [整形設定](.oxfmtrc.json)・[Lint と層別の import 制約](.oxlintrc.json)
- `domain/`・`shared/` から画面・サービス・ストア等の上位層を参照しない。共通コンポーネント・サービス・ストアから機能画面への依存も追加しない。Rust の共有契約は同期のデータ・プロトコルに限定し、Tauri コマンドや application 層から DB・通信の具象実装を直接参照しない。 [Rust のアーキテクチャテスト](src-tauri/tests/backend_architecture.rs)
- `src/platform/tauri/bindings.ts` は手編集禁止。Rust のコマンド・型を変更したら `npm run generate:tauri-bindings` で再生成する。`dist/`、`target/`、`src-tauri/gen/` は生成物。`signatures/version1/cla.json` は CLA ボットが管理する。 [バインディングの生成元](src-tauri/src/bindings_export.rs)・[CLA ワークフロー](.github/workflows/cla.yml)
- Web で共有するデータ操作は Rust のコマンド名（例 `app__world_recent_friend_counts`）を `crates/web/commands.txt` に追加する。`build.rs` がディスパッチを生成し、Rust の引数名を JSON の camelCase に対応づける。ホスト固有の認証・DB 起動処理は `crates/web/src/server.rs` にある。PC の任意ファイル読み取り・プロセス起動・デスクトップ IPC を Web RPC に公開しない。 [許可リストの生成処理](crates/web/build.rs)・[端末との責務分担](docs/desktop-agent.md)
- コミット前にステージ内容を確認する。Husky の pre-commit はリポジトリ全体を整形し、対象拡張子の変更済み・未追跡ファイルもステージする。 [pre-commit](.husky/pre-commit)・[ステージ対象の選択](scripts/stage-formatted-files.mjs)
- 翻訳は既存の用語集に従う。上流への PR は焦点を絞り、大きな機能は先に issue で合意を取る。上流は外観だけの変更を受け付けていない。 [用語集](src/localization/GLOSSARY.md)・[コントリビューション規約](CONTRIBUTING.md)
