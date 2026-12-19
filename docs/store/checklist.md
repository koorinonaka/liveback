# Microsoft Store 提出のチェックリスト

ユーザーが上から順に行う。1 行 1 操作。Partner Center の画面の名前は 2026-11 時点の英語表記で書いた。名前が変わっていたら、近い項目を探す。
開発者アカウントは Manent の提出で作ってある。発行者の値 (`publisher`・`publisher_display_name`) は `packaging/identity.toml` の `[store]` に入れてある。

## A. 名前を予約する

1. Partner Center (https://partner.microsoft.com/dashboard) で「Apps and games」を開く。
2. 「New product」から「MSIX or PWA app」を選ぶ。
3. 名前に `Liveback` を入れ、「Check availability」を押す。
4. 使えると出たら「Reserve product name」を押す。使えないと出たら、ここで止めて別の名前を決める。

## B. Identity の値を取ってリポジトリに書く

1. 予約した製品の「Product management」から「Product identity」を開く。
2. `Package/Identity/Name` の値を、`packaging/identity.toml` の `[store]` の `name` に書く。
3. `Package/Identity/Publisher` が `[store]` の `publisher` と同じことを確かめる。違ったら、表示の値で書き換える。
4. `Package/Properties/PublisherDisplayName` が `[store]` の `publisher_display_name` と同じことを確かめる。違ったら、表示の値で書き換える。
5. `scripts/New-Msix.ps1 -Identity store` を実行し、`publish\Liveback-<版>.msixupload` を作る。GitHub の Actions で作るときは、B の値を main に push してから Build の workflow を手動で実行し、artifact `liveback-msix` を取る。Build は毎回 MSIX も作る。
6. 任意: Windows App Certification Kit (`appcert.exe`) で `.msixupload` の中の `.msix` を検査する。検査はパッケージを入れて起動するので、GitHub 版の liveback を止めてから行う。

## C. 提出の中身を入れる

1. 製品の「Start your submission」を押す。
2. 「Pricing and availability」で価格を「Free」にする。
3. 同じ画面で、公開する市場を選ぶ (既定はすべての市場)。
4. 「Properties」でカテゴリを「Photo & video」にする。
5. 同じ画面のプライバシー ポリシーの質問 (個人情報へのアクセス・収集・送信) に「はい」と答え、出てきた URL の欄に `https://koorinonaka.github.io/liveback/privacy.html` を入れる。「いいえ」のままだと URL の欄は出ない。マイクの音声と画面を録画するので「はい」にする。
6. 同じ画面の Web サイトに `https://koorinonaka.github.io/liveback/` を、サポートの連絡先に `https://github.com/koorinonaka/liveback/issues` を入れる。
7. 同じ画面のシステム要件の推奨の列 (右) で、「DirectX」を「バージョン 11」にし、「グラフィックス」の自由記述の欄に `GPU with a hardware H.264 encoder` と書く。ハードウェアのエンコーダを選ぶ項目は無い。
8. 「Age ratings」で質問票 (IARC) に答える。Liveback は利用者どうしのやり取り、購入、位置情報、暴力や性的な内容を持たない。録画の中身は利用者の PC の画面で、本アプリは共有の機能を持たない。
9. 「Packages」に `.msixupload` を上げ、対象の端末を Desktop だけにする。
10. 「Submission options」の制限付きの機能の説明に、`runFullTrust` の理由を英語で書く (審査担当者が読む): `Liveback is a Win32 desktop screen recorder. It needs runFullTrust to record the screen with Windows.Graphics.Capture, to encode with the GPU's hardware encoder, and to stay running in the system tray.`
11. 「Store listings」で日本語 (ja-jp) を追加し、`docs/store/listing.ja.md` の各節を同じ名前の欄に貼る。
12. 「Store listings」で英語 (en-us) を追加し、`docs/store/listing.en.md` の各節を同じ名前の欄に貼る。
13. 各言語にスクリーンショットを上げる。画像は `docs/store/screenshots/<言語>/` にあり、順番は掲載情報の原稿の「スクリーンショット」の節にある。

## D. 提出する

1. 提出の概要の画面で、すべての項目が「Complete」になっていることを確かめる。
2. 「Submit to the Store」を押す。
3. 審査の結果のメールを待つ。不合格なら、メールにある理由をリポジトリのタスクに起こす。

## E. 版の更新を自動で出す準備 (1 回だけ)
タグを push すると、`.github/workflows/store.yml` が Build の MSIX を Store へ出す。次の値が secrets に無いと、警告を出して何も出さない。
1. Partner Center の「Account settings」から「Tenants」を開き、開発者アカウントに Microsoft Entra のテナントが関連付いていることを確かめる。無ければ、同じ画面で作るか関連付ける。
2. Microsoft Entra 管理センター (https://entra.microsoft.com) の「App registrations」で、アプリを 1 つ登録する。
3. 登録したアプリの「Certificates & secrets」でクライアント シークレットを作り、値を控える。値は作った直後にしか表示されない。
4. Partner Center の「Account settings」から「User management」の「Microsoft Entra applications」を開き、2 のアプリを追加して「Manager」の役割を付ける。役割が無いと、workflow は「Check for a submission in certification」の段で `401` (`Identity cannot be authorized`) を受けて止まる。
5. GitHub のこのリポジトリの「Settings」から「Secrets and variables」の「Actions」を開き、次の 4 つを登録する。
   - `STORE_TENANT_ID`: Entra の「Overview」の Tenant ID
   - `STORE_SELLER_ID`: Partner Center の「Account settings」にある Seller ID
   - `STORE_CLIENT_ID`: 2 のアプリの Application (client) ID
   - `STORE_CLIENT_SECRET`: 3 で控えた値
6. 前のタグを出し直すときは、Actions の「Store」を「Run workflow」で実行し、`run_id` にそのタグの Build の実行番号を入れる。`liveback-msix` は 7 日で消え、後の Build が走っても消える。出し直せるのは、その間だけ。
7. 手動の実行は既定 (`draft_only` にチェック) では、API で下書きを作るところで止まる。この下書きはコミット前なので、Partner Center の画面には出ない。画面には前の版の内容が出る。中身は実行ログの「Set the release notes」の段にある JSON で確かめる。Partner Center のその下書きは編集せず、「Submit for certification」も押さない。確かめたら、`draft_only` のチェックを外して同じ `run_id` で実行し直す。この実行が下書きを作り直し、審査に回す。

Store の「この版の新機能」には、`docs/store/listing.ja.md` と `listing.en.md` の「この版の新機能」の節から、`<版>: ` で始まる行が入る。日本語の掲載情報には日本語の行、ほかの言語には英語の行が入る。その版の行が無いと、workflow は止まる。
workflow は次の場合に Store を変えずに止まる。
- 審査中の提出がある。審査の結果を待ってから、6 の手順で出し直す。この場合の振る舞いはまだ実測していない。
- Partner Center で作った下書きがある。API はこの下書きを消せない。Partner Center で提出か削除をしてから、6 の手順で出し直す。

API で作った下書き (前の `draft_only` の実行で作ったもの) は、次の実行が消して作り直す。

## 提出の前に済ませること

- `site/privacy.html` が gh-pages に出ていて、上の URL で開けること。`site/` の変更を main に push すると、Pages の workflow が出す。
- `packaging/identity.toml` の `[store]` の `name` が埋まっていること (B)。空のままだと `New-Msix.ps1` は `-Identity store` で止まる。
- スクリーンショットに、ほかの会社のゲームやアプリの画面が写っていないこと。Manent は 2026-11-15 に、製品を直接撮っていない画像で 10.1.1.3 の不合格を受けた。
- パッケージに `unvirtualizedResources` を入れないこと。Manent は 2026-11-20 に、この capability で 10.6.3 の不合格を受けた。
