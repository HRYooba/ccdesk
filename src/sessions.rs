//! セッション一覧の永続ストア（ドメイン層。UI は含まない）。
//!
//! **`~/.ccdesk/sessions.json` が一覧の正本。** 前景起動（`claude --session-id <uuid>`）は
//! `~/.claude/jobs/*/state.json` に痕跡を残さないので、「どのセッションが存在するか」を
//! ccdesk 自身が持つ必要がある。
//!
//! **[`crate::session`]（PTY のクライアント）とは別物**: あちらは「今開いている端末」、
//! ここは「一覧に載る行」。プロセスが死んでも行は残る（動かすものが無い行 ＝ Stopped
//! として描かれるだけで、状態そのものは保存しない ＝ [`SessionRow`]）。
//!
//! パスは引数で受ける（[`SessionStore::new`]）。テストが実ユーザーの `~/.ccdesk` を
//! 絶対に触らないためと、「ファイルがどこにあるか」の知識を
//! [`SessionStore::detect`] 1 箇所に閉じるため。
//!
//! **共有ファイルへの安全な書き込みは lib 側の 1 実装を使う**（advisory lock と
//! tmp → rename）。ここが持つのは「どのファイルをどのロックで守り、どれだけ待つか」と
//! 「一覧をどうマージするか」だけで、書き方そのものは持たない。

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};

use ccdesk::{lock_path_for, write_json_atomically, Lock, LockExt, LOCK_STALE};

use crate::backend::Kind;

/// 保管ファイルのトップレベルキー（`{"sessions": [ … ]}`）
const SESSIONS_KEY: &str = "sessions";
/// 行 1 件のキー。**読みと書きで同じ定数を使う**（片側だけ直した状態を作らない）
const ID_KEY: &str = "session_id";
const CWD_KEY: &str = "cwd";
const TRANSCRIPT_KEY: &str = "transcript";
const PINNED_KEY: &str = "pinned";
const KIND_KEY: &str = "kind";
/// 行が今動かしている会話（[`Conversation`]）。**空文字が「まだ分からない」**で、
/// キーそのものは常に書く ＝ [`LEGACY_AGENT_ID_KEY`] しか知らない古い行と、
/// 新しい形式で「分からない」と書かれた行が保存の形で区別できる
const CONVERSATION_KEY: &str = "conversation";
/// 0.11 以前が書いた会話 ID（**読み専用**）。当時は codex の行にしか載らず、
/// claude の行は「行 ID ＝ 会話 ID」だったので何も書かれていない
/// （移行は [`SessionRow::from_json`]）
const LEGACY_AGENT_ID_KEY: &str = "agent_id";
const LAST_OPENED_AT_KEY: &str = "last_opened_at";
const CREATED_AT_KEY: &str = "created_at";
const UPDATED_AT_KEY: &str = "updated_at";

/// 保管ファイルの read-modify-write を直列化するロックの待ち時間。
///
/// **プロセス内 Mutex では足りない。** ccdesk は複数起動でき `sessions.json` は
/// 共有なので、「インスタンス 1 のピン留め」と「インスタンス 2 の状態更新」が
/// 重なると後着が前着を無かったことにする（[`merge_sessions`] が守る不変条件は、
/// 読みと書きの間に他インスタンスの書き込みが挟まらないことが前提）。
///
/// 守る区間は小さなファイル 1 本の読み書きだけ（ネットワークも子プロセスも無い）
/// なので短くてよく、**無限には待たない**
/// （取れなければ書かずに諦め、次の保存でもう一度載せに行く）
const STORE_LOCK_WAIT: Duration = Duration::from_secs(2);

/// セッションの identity（claude の `sessionId` = UUID）。
///
/// **newtype にしてある理由**: 移行前の一覧は `short`（jobs ディレクトリ名）で、
/// 移行後は `sessionId` になる。どちらも素の `String` だと**半分だけ直しても
/// コンパイルが通る** ＝ 「jobs の short をセッション ID として渡す」ような
/// 取り違えが型で止まらない。
///
/// **`Deref<Target = str>` は実装しない。** 実装すると `&SessionId` が `&str` として
/// 素通りしてしまい、この型を作った目的（暗黙の混同を止める）が消える。
/// 文字列が要る場所は [`Self::as_str`] で明示的に降ろす
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct SessionId(String);

impl SessionId {
    pub(crate) fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// 空の ID は行の identity になれない（読みで捨てる判断に使う）
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// 人に見せる短い ID。**`ccdesk list` も画面もここを読む**ので、
    /// 一覧に出た 8 桁とサイドバー・ペイン枠に出る 8 桁が食い違わない。
    ///
    /// **そのまま宛先として通る長さ**（[`crate::relay::resolve`] は id を
    /// 前方一致で解くので、8 桁が衝突しない限り一意に解ける）。衝突しても
    /// 黙って 1 つ目へ送るのではなく候補を並べて失敗するので、
    /// 短く切ったことが誤配に化けることはない
    pub(crate) fn short(&self) -> String {
        self.0.chars().take(SHORT_ID_COLS).collect()
    }
}

/// [`SessionId::short`] の桁数。**桁の予算（サイドバーの行末・ペイン枠）が
/// この値に乗る**ので、切る長さを画面側に書き写さない。
///
/// UUID の先頭 8 桁は ASCII の 16 進 ＝ **文字数と表示桁が一致する**
/// （表示幅を測り直さなくてよい根拠）
pub(crate) const SHORT_ID_COLS: usize = 8;

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// **その行が今動かしている会話。** 行の identity（[`SessionId`]）とは別物。
///
/// # なぜ別物なのか
///
/// **1 セッション = 1 行**なので、セッションの中で `/clear` `/resume` `/new` を打って
/// 会話が変わっても行は変わらない（サイドバーに行は増えない）。行が固定なぶん、
/// 「今どの会話か」は行が持つしかない。
///
/// # なぜ 3 状態なのか
///
/// **渡した ID と、agent が名乗った ID は違う意味を持つ。** 渡しただけの ID で
/// `claude -r` を打つと、まだ 1 ターンも終わっていない会話では
/// `No conversation found` になる。codex に至っては渡す手段が無く
/// （`--session-id` 相当が無い）、ID は codex が採番して hook で名乗るまで
/// 存在しない。**だから「確かめた」だけを再開に使う**（[`Self::observed`]）。
///
/// claude と codex はこの型の上では同じ 1 本の経路を通る:
/// claude は起動時に UUID を採番して [`Self::Assigned`] から始まり、
/// codex は [`Self::Unknown`] から始まる。どちらも hook が名乗った時点で
/// [`Self::Observed`] へ移る（[`Self::observe`]）
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Conversation {
    /// 会話が分からない。codex を起こした直後（codex が採番する）と、
    /// hook が 1 度も届いていない行がここに居る
    #[default]
    Unknown,
    /// 起動時に渡した ID。**agent がまだ名乗っていない**ので再開には使わない
    Assigned(String),
    /// hook が名乗った ID。**再開に使えるのはこれだけ**
    Observed(String),
}

impl Conversation {
    /// 分かっている限りの会話 ID（確かめたかは問わない）。
    /// **表示名の引き当てに使う**（transcript の場所は ID だけで決まる）
    pub(crate) fn id(&self) -> Option<&str> {
        match self {
            Self::Unknown => None,
            Self::Assigned(id) | Self::Observed(id) => Some(id),
        }
    }

    /// **確かめた**会話 ID。再開（`claude -r <id>` / `codex resume <id>`）に
    /// 渡してよいのはこれだけ
    pub(crate) fn observed(&self) -> Option<&str> {
        match self {
            Self::Observed(id) => Some(id),
            _ => None,
        }
    }

    /// 起動時に渡した ID を記録する（None ＝ 渡していない ＝ codex の新規）。
    ///
    /// **同じ会話を確かめ済みなら格を下げない**: 再開（`Observed` の ID を
    /// 渡し直す）で `Assigned` へ落ちると、hook が名乗り直すまでの数秒だけ
    /// その行が「再開できない行」に見える
    pub(crate) fn assign(&mut self, id: Option<String>) {
        match id {
            Some(id) if self.id() == Some(id.as_str()) => {}
            Some(id) => *self = Self::Assigned(id),
            None => *self = Self::Unknown,
        }
    }

    /// hook が名乗った ID を記録する。**変わったときだけ true**
    /// （呼び手が保存の要否に使う ＝ 毎周 `sessions.json` を書き直さない）
    pub(crate) fn observe(&mut self, id: &str) -> bool {
        if self.observed() == Some(id) {
            return false;
        }
        *self = Self::Observed(id.to_string());
        true
    }
}

/// 一覧に載る 1 行。**プロセスが死んでも残る**のがライブ状態（`~/.claude/sessions/`）
/// との違い。
///
/// # 行が持たないもの
///
/// **表示名も state も持たない。** どちらも正本が別にあり、行に写しを置くと
/// 「保存値」と「正本」の 2 本立てになってズレても気づけない。実害はどちらでも
/// 同じ形で出た:
///
/// - 表示名: 保存値が `new session` のまま固定される（正本は transcript ＝
///   [`crate::title::Titles::of`] が描画のたびに導く）
/// - state: ccdesk が異常終了すると保存値が最後の観測のまま固まり、
///   死んでいる行が `Needs input` を出し続ける。逆に窓を閉じた行へ保存値を
///   書き戻すと、hook が持つ新しい記録より古い値が残る（実データでは
///   「保管が `blocked`・hook が `stopped`」と「保管が `stopped`・hook が `blocked`」が
///   同時に存在した）。state は描画のたびに導く（[`crate::ui`]）
///
/// # 2 つの時刻の役割
///
/// **`updated_at` と `last_opened_at` は別の問いに答える**（同じ材料を見ない）:
///
/// - `updated_at` ＝ **この保管の中身が最後に変わった時刻**。使うのは
///   [`merge_sessions`] の後勝ち判定だけ。ユーザーの操作（ピン留め等）で進むが、
///   姿を変えない操作（`mark as read` 等）では進めない ＝ 他インスタンスの
///   本当の変更を後勝ち判定で踏み潰さないため
/// - `last_opened_at` ＝ **最後にその行を開いた時刻**。未読の判定に使うが、
///   相手は `updated_at` ではなく **hook の `at`**（[`crate::hooks::HookStates::unread`]）＝
///   「claude が何か言ったのが最後に開いた後か」。だから ccdesk を起動し直しても、
///   ピン留めしても未読は生えない
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SessionRow {
    /// 行の identity（[`SessionId`]）
    pub(crate) session_id: SessionId,
    /// どの agent の行か。**保存値が無い行は claude**（[`Kind`] の既定）:
    /// この項目より前に作られた行は全部 claude なので、既定が移行の答えになる
    pub(crate) kind: Kind,
    /// **その行が今動かしている会話**（[`Conversation`]）。行の ID とは別物で、
    /// ペインの中の `/clear` `/resume` `/new` でこちらだけが変わる
    pub(crate) conversation: Conversation,
    pub(crate) cwd: String,
    /// **解決済みの transcript の場所。** cwd から毎回導かない理由は、cwd が
    /// 動く値だから（セッションは走行中に git worktree へ移れる）。不変であるはずの
    /// パスを動く値から導くのが誤りだったので、解決した結果をここに記録する。
    /// 消えていたら解決し直す（[`crate::title::Titles::refresh_all`]）
    pub(crate) transcript: Option<PathBuf>,
    pub(crate) pinned: bool,
    /// 最後にその行を開いた時刻（ms）。未読の判定材料
    pub(crate) last_opened_at: u64,
    pub(crate) created_at: u64,
    /// 保管の中身が最後に変わった時刻（ms）。**マージの後勝ち判定に使う**
    /// （[`merge_sessions`]）ので、行の内容を変えたら必ず進める
    pub(crate) updated_at: u64,
}

impl SessionRow {
    /// 新しい行。`now` は epoch ms。**時計は引数で受ける**（呼び出し側が 1 度読んだ
    /// 値を行に揃えられる ＝ 同じ操作で作った行の時刻がばらけない）
    pub(crate) fn new(session_id: SessionId, cwd: impl Into<String>, now: u64) -> Self {
        Self {
            session_id,
            // **既定は claude。** codex の行は起こす側が明示する
            // （`crate::app` の `start_foreground`）
            kind: Kind::default(),
            // **起こす前の行は会話を持たない。** claude は起動時に採番した UUID を
            // `assign` し、codex は hook が名乗るまで Unknown のまま
            conversation: Conversation::Unknown,
            cwd: cwd.into(),
            transcript: None,
            pinned: false,
            // 作った時点では未読にしない（作ったのはユーザー自身の操作）
            last_opened_at: now,
            created_at: now,
            updated_at: now,
        }
    }

    fn to_json(&self) -> Value {
        json!({
            ID_KEY: self.session_id.as_str(),
            CWD_KEY: self.cwd,
            KIND_KEY: self.kind.as_str(),
            // **確かめた会話だけを保存する。** 渡しただけの ID（[`Conversation::Assigned`]）は
            // 次の起動では何も指さない（その会話は 1 ターンも終わっていない）ので、
            // 残すと再起動後に存在しない会話を再開しに行く。
            // **キーは常に書く**（空文字 ＝ 分からない）: 書かないと、0.11 以前の
            // 行（[`LEGACY_AGENT_ID_KEY`] しか持たない）と区別できなくなる
            CONVERSATION_KEY: self.conversation.observed().unwrap_or_default(),
            // 解決できていない行はキーごと出さない（「まだ解決していない」と
            // 「解決したが空だった」を保存の形で作り分けない）
            TRANSCRIPT_KEY: self.transcript.as_ref().map(|p| p.to_string_lossy()),
            PINNED_KEY: self.pinned,
            LAST_OPENED_AT_KEY: self.last_opened_at,
            CREATED_AT_KEY: self.created_at,
            UPDATED_AT_KEY: self.updated_at,
        })
    }

    /// **読みは寛容**（[`ccdesk::load_state_list`] と同じ方針）: 型が違う項目は
    /// 既定値として読む。**identity を持たない行だけは捨てる**
    /// （`session_id` が無い行はマージのキーが無く、残しても何も指せない）
    fn from_json(value: &Value) -> Option<Self> {
        let text = |key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let flag = |key: &str| value.get(key).and_then(Value::as_bool).unwrap_or(false);
        let ms = |key: &str| value.get(key).and_then(Value::as_u64).unwrap_or(0);
        let session_id = SessionId::new(text(ID_KEY));
        if session_id.is_empty() {
            return None;
        }
        // 知らない綴り（未来の版が書いた agent）は既定へ倒す ＝ 行が消えるより
        // claude として出る方が、少なくとも一覧から辿れる
        let kind = Kind::parse(&text(KIND_KEY)).unwrap_or_default();
        Some(Self {
            conversation: conversation_of(value, &session_id, kind),
            session_id,
            kind,
            cwd: text(CWD_KEY),
            transcript: value
                .get(TRANSCRIPT_KEY)
                .and_then(Value::as_str)
                .filter(|p| !p.is_empty())
                .map(PathBuf::from),
            pinned: flag(PINNED_KEY),
            last_opened_at: ms(LAST_OPENED_AT_KEY),
            created_at: ms(CREATED_AT_KEY),
            updated_at: ms(UPDATED_AT_KEY),
        })
    }
}

/// 保存された行から会話を読む。**0.11 以前の行の移行がここ 1 箇所**。
///
/// 当時は「行 ID ＝ claude の会話 ID」で（ccdesk が `--session-id` で採番を
/// 強制していた）、会話 ID を別に持つのは codex の行だけだった。行 ID と会話を
/// 切り離した今、その前提のまま読むと **claude の既存行が会話を失う**
/// （transcript が引けず名前が `new session` へ戻り、再開もできなくなる）。
///
/// 段は 3 つで、上から順に:
///
/// | 保存の形 | 書いたのは | 読み |
/// |:--|:--|:--|
/// | `conversation` が空でない | 今の形式 | 確かめた会話 |
/// | `conversation` が空 | 今の形式 | まだ分からない |
/// | `conversation` が無い | 0.11 以前 | codex は `agent_id`、claude は行 ID |
fn conversation_of(value: &Value, session_id: &SessionId, kind: Kind) -> Conversation {
    let text = |key: &str| value.get(key).and_then(Value::as_str);
    if let Some(stored) = text(CONVERSATION_KEY) {
        return match stored.is_empty() {
            true => Conversation::Unknown,
            false => Conversation::Observed(stored.to_string()),
        };
    }
    // ここから下は 0.11 以前が書いた行。**`Observed` として読む**のは、
    // どちらの値も「その会話が実在した」ことが確かめられている値だから
    // （codex の `agent_id` は hook が名乗った値、claude の行 ID は
    // ccdesk が押し付けて transcript にそのまま載っていた値）
    if let Some(legacy) = text(LEGACY_AGENT_ID_KEY).filter(|id| !id.is_empty()) {
        return Conversation::Observed(legacy.to_string());
    }
    match kind {
        Kind::Claude => Conversation::Observed(session_id.as_str().to_string()),
        // 会話 ID を持たない codex の行は当時も再開できなかった（行メニューの
        // `open` が無効化されていた）ので、失うものは無い
        Kind::Codex | Kind::Antigravity => Conversation::Unknown,
    }
}

/// セッション一覧の保管ストア。保管先は引数で注入する（[`Self::new`]）
pub(crate) struct SessionStore {
    /// 保管ファイル（`~/.ccdesk/sessions.json`）
    store: PathBuf,
    lock_wait: Duration,
    lock_stale: Duration,
    /// 「ディスク上の一覧はこうなっている」とこのインスタンスが最後に判断した内容。
    /// **書き込みのマージの基準**（[`merge_sessions`]）で、読み（[`Self::list`]）と
    /// **実際にディスクへ書いた内容**（[`Self::store`]）で更新する。
    ///
    /// **ストアが持つ**のは、基準を進めてよい瞬間（＝ 書けたことが確認できた瞬間）が
    /// ロックの内側にしか無いため。呼び出し側に持たせると「書けたか」と「基準」が
    /// 別の場所に分かれ、片方だけ進んだ状態を作れてしまう。
    ///
    /// **持つのは ID だけ。** マージが基準に問うのは「この行を知っていたか」だけ
    /// なので（[`merge_sessions`]）、行の中身まで複製して持つ理由が無い
    /// （2 秒周期の読みのたびに全行のディープコピーが走っていた）
    baseline: Mutex<std::collections::HashSet<SessionId>>,
}

impl SessionStore {
    pub(crate) fn new(store: PathBuf) -> Self {
        Self {
            store,
            lock_wait: STORE_LOCK_WAIT,
            lock_stale: LOCK_STALE,
            baseline: Mutex::new(std::collections::HashSet::new()),
        }
    }

    /// 既定パスのストア。ホームが取れない環境では None
    pub(crate) fn detect() -> Option<Self> {
        Some(Self::new(ccdesk::sessions_store_path()?))
    }

    /// 保管ファイル用の advisory lock（`~/.ccdesk/sessions.json.lock`）。
    /// 導出は claude と同じ [`lock_path_for`]（ロック名の規則を 2 通り持たない）
    fn store_lock(&self) -> PathBuf {
        lock_path_for(&self.store)
    }

    /// 一覧を読む。**ロックを取らない**のは、書き込みが tmp → rename で原子的なので
    /// 中途の JSON を読むことがないため
    /// （読みのたびに待つと、周期的に呼ぶ側が他インスタンスの書き込みで止まる）。
    ///
    /// **読んだ内容が以降の書き込みでマージする基準になる**（[`merge_sessions`]）
    pub(crate) fn list(&self) -> Vec<SessionRow> {
        let rows = read_rows(&self.store);
        *self.baseline() = ids_of(&rows);
        rows
    }

    /// 一覧の保存。**差分ではなく全量で渡し、永続化された一覧を返す**
    /// （渡した一覧と保存された一覧は一致しない ＝ 他インスタンスの行が増える）。
    ///
    /// 書けなかったとき（ロックが取れない・tmp 書き込みや rename の失敗）は
    /// **基準を動かさず渡された一覧を返す**: ディスクが動いていないのに
    /// 「こう書いた」と記録すると、消したはずの行が次の保存で
    /// 「他インスタンスが作った行」と分類されて復活する
    pub(crate) fn store(&self, next: &[SessionRow]) -> Vec<SessionRow> {
        // **基準を保持したままファイルのロックを取る**（順序はここと [`Self::list`] で
        // 1 通り ＝ 逆順を作らない）。こうすると読みと書きが基準を同時に動かさないので、
        // 「読んだ内容」と「書いた内容」のどちらが基準になったか分からない状態が消える
        let mut baseline = self.baseline();
        let Ok(_guard) = Lock::acquire(&self.store_lock(), self.lock_wait, self.lock_stale) else {
            return next.to_vec();
        };
        // 読みと書きの間に他インスタンスの書き込みを挟ませない（ロックの内側で読む）
        let merged = merge_sessions(&read_rows(&self.store), &baseline, next);
        let document = json!({
            SESSIONS_KEY: merged.iter().map(SessionRow::to_json).collect::<Vec<_>>()
        });
        if write_json_atomically(&self.store, &document).is_err() {
            return next.to_vec();
        }
        *baseline = ids_of(&merged);
        merged
    }

    fn baseline(&self) -> std::sync::MutexGuard<'_, std::collections::HashSet<SessionId>> {
        self.baseline.lock_recover()
    }
}

/// マージの基準に持つ ID 集合（[`SessionStore::baseline`]）
fn ids_of(rows: &[SessionRow]) -> std::collections::HashSet<SessionId> {
    rows.iter().map(|row| row.session_id.clone()).collect()
}

/// 保管ファイルの行一覧（無い・壊れている・書き換え途中はすべて空 ＝
/// 読みの寛容さは [`ccdesk::read_json`] の契約）。
/// identity を持たない行は捨てる（[`SessionRow::from_json`]）
fn read_rows(path: &Path) -> Vec<SessionRow> {
    ccdesk::read_json(path)
        .as_ref()
        .and_then(|value| value.get(SESSIONS_KEY))
        .and_then(Value::as_array)
        .map(|rows| rows.iter().filter_map(SessionRow::from_json).collect())
        .unwrap_or_default()
}

/// 保存する一覧を、**ディスク上の一覧と突き合わせて**決める。
///
/// **なぜマージするか**: ccdesk は複数起動でき `sessions.json` は共有なので、
/// メモリ上の写しをそのまま書くと、その間に別のインスタンスが起こしたセッションが
/// 一覧から消える（＝ そのセッションはどのウィンドウからも開けなくなる。
/// プロセスは生きているのに行だけ消えるので、ユーザーには「消えた」としか見えない）。
/// [`crate::source`] の登録プロジェクトと同じ問題で、同じ形で解く。
///
/// **意味論**:
/// - 同一性は [`SessionId`]（行の identity。表示名や cwd では判定しない）
/// - `baseline` は「ディスクはこうなっている」とこのインスタンスが最後に判断した一覧。
///   `next` との差が**このインスタンスの操作**なので、消した / 知らないを区別できる
/// - **両方に居る行は `updated_at` が新しい方**を採る。行の中身（cwd・transcript・
///   ピン留め）は最後に触った側が正しく、こちらの写しが古いなら
///   他インスタンスの変更を踏み潰してはいけない
/// - **既読（`last_opened_at`）だけは行の内容の後勝ちに乗せない、別軸の値。**
///   「このユーザーがどこまで見たか」は `updated_at` が答える「行の内容が最後に
///   変わったのはどちらか」とは別の問いなので、勝った行を丸ごと差し替える判定に
///   混ぜない。`last_opened_at` は各インスタンスで単調増加（[`crate::app`] の
///   `mark_read` が巻き戻しを拒む）なので、**勝った側へもう一方の値を `max` で
///   当てるだけで安全**に両立できる。行の内容の後勝ちに混ぜてしまうと、
///   「既読にしただけ」で `updated_at` が進み、他インスタンスが先に書いた
///   本当の変更（ピン留め等）ごと踏み潰す（`mark_read` が `updated_at` を
///   進める実装だったときに実際に起きたバグ）
/// - `baseline` に居て `next` に居ない行は**このインスタンスが削除した**ので、
///   ディスクに残っていても落とす（削除がこのインスタンスの以降の書き込みで復活しない）
/// - どちらにも居ない ＝ ディスクにしか居ない行は他インスタンスが作ったセッション。
///   **`next` の後ろへ足す**（自分が基準を取った後に作られた ＝ 自分の行より新しい）
///
/// 単独起動なら `disk` は `baseline` と一致するので、結果は `next` そのもの
/// （＝ マージが入っても通常の 1 プロセス動作は何も変わらない）。
///
/// **上限は設けない。** 登録プロジェクト（自動登録なので溢れる）と違い、行が増えるのは
/// ユーザーがセッションを起こしたときだけで、減らす手段（削除）もある。
/// 上限で押し出すと**ユーザーが起こしたセッションが黙って一覧から消える**
///
/// **守れないこと**: 「削除した行が二度と復活しない」保証は無い。他インスタンスが
/// 自分の一覧にその行を持ったまま書けば戻る（[`crate::source`] の `merge_projects` と
/// 同じ性質）。削除をもう一度押せば済む頻度の問題として割り切っている
fn merge_sessions(
    disk: &[SessionRow],
    baseline: &std::collections::HashSet<SessionId>,
    next: &[SessionRow],
) -> Vec<SessionRow> {
    let mut merged: Vec<SessionRow> = next.to_vec();
    for row in disk {
        match merged
            .iter_mut()
            .find(|mine| mine.session_id == row.session_id)
        {
            // 両方が知っている行 ＝ 後に触った側の内容を採るが、既読（last_opened_at）
            // だけは行の内容とは別に、両方の大きい方を当てる（単調増加なので安全。
            // 勝った側にもう一方の既読を上書きで消させない）
            Some(mine) if row.updated_at > mine.updated_at => {
                let last_opened_at = mine.last_opened_at.max(row.last_opened_at);
                *mine = row.clone();
                mine.last_opened_at = last_opened_at;
            }
            Some(mine) => mine.last_opened_at = mine.last_opened_at.max(row.last_opened_at),
            // baseline に居る ＝ このインスタンスが削除した行なので足さない
            None if baseline.contains(&row.session_id) => {}
            None => merged.push(row.clone()),
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    // 取り残し tmp の判定と保持期間は lib 側（tmp 名を決める場所）が持つ
    use ccdesk::{is_leftover_tmp, TMP_KEEP};

    /// **人に見せる ID は宛先として通る形でなければ意味が無い。**
    /// `ccdesk list` も画面も [`SessionId::short`] を読むので、桁数が
    /// [`SHORT_ID_COLS`] と食い違わないことをここで固定する。
    ///
    /// 8 桁に満たない ID（テストの手組みや壊れた保管）でも切り詰めずに
    /// そのまま返す ＝ 短いことを理由に空にしない
    #[test]
    fn the_short_id_is_a_prefix_that_can_be_typed_back_as_a_target() {
        let full = "0123abcd-4567-89ef-0123-456789abcdef";
        let short = SessionId::new(full).short();
        assert_eq!(short.chars().count(), SHORT_ID_COLS);
        assert!(full.starts_with(&short), "{short:?} is not a prefix of {full:?}");
        // 短い ID はそのまま返る（切り詰めも詰め物もしない）
        assert_eq!(SessionId::new("abc").short(), "abc");
        assert_eq!(SessionId::default().short(), "");
    }

    /// テスト専用の保管先。**実ユーザーの `~/.ccdesk` を絶対に触らない**ための境界
    /// （安全な置き場の実装は [`crate::testutil::TempDir`] 1 つ。
    /// ここが持つのは保管ファイルの名前だけ）
    struct TempStore(crate::testutil::TempDir);

    impl TempStore {
        fn new(test: &str) -> Self {
            Self(crate::testutil::TempDir::new("sessions", test))
        }

        fn path(&self) -> PathBuf {
            self.0.join("sessions.json")
        }

        fn store(&self) -> SessionStore {
            SessionStore::new(self.path())
        }

        /// 待ち時間を詰めたストア（ロック競合を有界時間でテストするため）
        fn store_with_short_wait(&self) -> SessionStore {
            let mut store = self.store();
            store.lock_wait = Duration::from_millis(50);
            store
        }
    }

    /// テスト用の行。`updated_at` はマージの後勝ち判定に効くので明示で受ける。
    /// 行の中身の違いは `cwd`（表示名も state も行が持たないので比較材料にできない）
    fn row(id: &str, cwd: &str, updated_at: u64) -> SessionRow {
        SessionRow {
            updated_at,
            ..SessionRow::new(SessionId::new(id), cwd, 1_000)
        }
    }

    fn ids(rows: &[SessionRow]) -> Vec<&str> {
        rows.iter().map(|r| r.session_id.as_str()).collect()
    }

    /// **行の identity は [`SessionId`] だけ。** 表示名・cwd が同じでも別の行になり、
    /// 逆に中身が違っても ID が同じなら同じ行（マージが同一視する単位）
    #[test]
    fn a_row_is_identified_by_its_session_id() {
        let a = row("11111111-1111-4111-8111-111111111111", "C:\\dev\\same", 1);
        let mut b = a.clone();
        b.session_id = SessionId::new("22222222-2222-4222-8222-222222222222");
        assert_ne!(a, b, "became the same row despite different IDs");
        assert_eq!(a.session_id.as_str(), a.session_id.to_string());

        let disk = [row("a", "C:\\dev\\disk", 2)];
        let next = [row("a", "C:\\dev\\local", 1)];
        assert_eq!(
            merge_sessions(&disk, &ids_of(&[]), &next).len(),
            1,
            "same-ID row split into two"
        );
    }

    /// **他インスタンスが起こしたセッションを消さない**（マージが要る理由そのもの）。
    /// ディスクにしか居ない行は自分が基準を取った後に作られたので、末尾へ回して残す
    #[test]
    fn merging_keeps_sessions_started_by_another_instance() {
        let baseline = [row("shared", "C:\\dev\\shared", 1)];
        let disk = [row("shared", "C:\\dev\\shared", 1), row("from-b", "C:\\dev\\b", 2)];
        let next = [row("shared", "C:\\dev\\shared", 1), row("from-a", "C:\\dev\\a", 3)];
        assert_eq!(
            ids(&merge_sessions(&disk, &ids_of(&baseline), &next)),
            ["shared", "from-a", "from-b"],
            "another instance's session is missing from the list"
        );
    }

    /// 単独起動なら結果はメモリ上の写しそのもの（マージが通常動作を変えない）。
    /// ディスクが読めなかった場合（空で渡る）も同じ
    #[test]
    fn merging_is_a_no_op_for_a_single_instance() {
        let next = [row("a", "C:\\dev\\a", 1), row("b", "C:\\dev\\b", 2)];
        assert_eq!(merge_sessions(&next, &ids_of(&next), &next), next);
        assert_eq!(merge_sessions(&[], &ids_of(&next), &next), next);
    }

    /// **両方が知っている行は後に触った側が勝つ。** 他インスタンスが状態を
    /// 更新した行を、こちらの古い写しで踏み潰さない（逆にこちらが新しければ残す）
    #[test]
    fn merging_takes_the_more_recently_updated_row() {
        let baseline = [row("s", "C:\\dev\\before", 1)];
        let disk = [row("s", "C:\\dev\\changed-by-b", 5)];
        let next = [row("s", "C:\\dev\\before", 1)];
        let merged = merge_sessions(&disk, &ids_of(&baseline), &next);
        assert_eq!(merged[0].cwd, "C:\\dev\\changed-by-b", "clobbered another instance's update");

        // こちらの方が新しければこちらが残る（自分の操作が保存の往復で巻き戻らない）
        let next = [row("s", "C:\\dev\\changed-by-a", 9)];
        let merged = merge_sessions(&disk, &ids_of(&baseline), &next);
        assert_eq!(merged[0].cwd, "C:\\dev\\changed-by-a", "own change got rolled back");
    }

    /// **既読（`last_opened_at`）はマージの後勝ち判定とは別軸で生き残る。**
    ///
    /// A がこの行を開いて既読にしても、`mark_read`（[`crate::app`]）は
    /// `updated_at` を進めない（進めると、既読にしただけで他インスタンスの
    /// 本当の変更を踏み潰す事故になる。詳しくは `merge_sessions` の doc）。
    /// ここでは、A の写し（`next`）が行の内容の比較で**そのまま勝つ**側でも、
    /// A の既読（もともと `next` 側が持っている、B より新しい値）が
    /// 巻き戻らずに残ることを固定する。
    ///
    /// **わざと disk 側にも（A の既読より古い）`last_opened_at` を持たせてある**:
    /// 単に `mine.last_opened_at` へ触れず放置する実装でも一見通ってしまうテストに
    /// しないため。もし実装が `mine.last_opened_at = row.last_opened_at` と
    /// 無条件の上書きになっていれば（`max` を取り忘れていれば）、この disk 側の
    /// 古い値で A の既読が巻き戻り、ここで落ちる
    #[test]
    fn merging_keeps_a_read_row_over_an_older_unrelated_write() {
        let baseline = [row("s", "C:\\dev\\api", 1)];
        // A: この行を開いて既読にした（last_opened_at だけ進む。updated_at は不動）
        let next = [SessionRow { last_opened_at: 5_000, ..row("s", "C:\\dev\\api", 1) }];
        // B: 内容の実変更は無く（updated_at は next と同じ＝比較で next が勝つ）、
        // 既読にも触れていない（last_opened_at は A の既読より古いまま）
        let disk = [SessionRow { last_opened_at: 1_000, ..row("s", "C:\\dev\\api", 1) }];
        let merged = merge_sessions(&disk, &ids_of(&baseline), &next);
        assert_eq!(
            merged[0].last_opened_at, 5_000,
            "a newer read was rolled back by an older, unrelated write"
        );
    }

    /// **逆向き: B の本当の変更（ピン留め等）と A の既読は、両方とも生き残る。**
    ///
    /// これが「行の内容の後勝ちに既読を混ぜない」（案B）を選んだ理由そのもの。
    /// 混ぜていれば（既読も `updated_at` を進めていれば）、A が既読にしただけで
    /// B のピン留めより `updated_at` が新しくなり、行ごと勝って B の変更を
    /// 踏み潰していた。既読を別軸にしたことで、**行の内容は本当に新しい方
    /// （B）が勝ちつつ、既読（A）も一緒に残る**
    #[test]
    fn merging_keeps_both_a_newer_real_change_and_a_newer_read() {
        let baseline = [row("s", "C:\\dev\\before", 1)];
        // A: 内容は変えず、この行を開いて既読にしただけ（last_opened_at だけ進む）
        let next = [SessionRow { last_opened_at: 5_000, ..row("s", "C:\\dev\\before", 1) }];
        // B: 本当の変更（cwd で表す。ピン留め等と同種の「行の内容」の変更）を
        // した。既読には触れていない（last_opened_at は古いまま）
        let disk = [SessionRow { last_opened_at: 1_000, ..row("s", "C:\\dev\\changed-by-b", 9) }];
        let merged = merge_sessions(&disk, &ids_of(&baseline), &next);
        assert_eq!(merged[0].cwd, "C:\\dev\\changed-by-b", "B's real change was lost");
        assert_eq!(merged[0].last_opened_at, 5_000, "A's read was lost");
    }

    /// **削除した行は、このインスタンスの以降の書き込みでは復活しない。** baseline に
    /// 居て next に居ない行は「このインスタンスが削除した」ので、ディスクに残っていても
    /// 落とす（全量の写しだけでは「削除した」と「知らない」が区別できない ＝
    /// マージの基準が要る理由）
    #[test]
    fn merging_keeps_a_deleted_row_out_of_this_instances_own_writes() {
        let baseline = [row("keep", "C:\\dev\\keep", 1), row("dropped", "C:\\dev\\drop", 1)];
        let disk = [row("keep", "C:\\dev\\keep", 1), row("dropped", "C:\\dev\\drop", 9)];
        let next = [row("keep", "C:\\dev\\keep", 1)];
        assert_eq!(
            ids(&merge_sessions(&disk, &ids_of(&baseline), &next)),
            ["keep"],
            "deleted row came back (even though the disk side is newer)"
        );
    }

    /// 保存して読み直すと同じ行が返る（全項目が往復する）。
    /// **保存表記の読み書きが対で揃っているか**をここで固定する
    #[test]
    fn rows_round_trip_through_the_file() {
        let temp = TempStore::new("rows_round_trip_through_the_file");
        let store = temp.store();
        let mut written = SessionRow::new(
            SessionId::new("8a1c0f52-0b3e-4a6d-9f11-2c7d5e8b0a34"),
            "C:\\dev\\shop-app",
            1_700_000_000_000,
        );
        written.transcript = Some(PathBuf::from("C:\\Users\\me\\.claude\\projects\\p\\s.jsonl"));
        written.pinned = true;
        written.last_opened_at = 1_700_000_000_500;
        written.updated_at = 1_700_000_001_000;

        assert_eq!(store.store(&[written.clone()]), [written.clone()]);
        // 読み直しは別のストア（起動しなおしと同じ ＝ メモリ上の写しを見ていない）
        assert_eq!(temp.store().list(), [written]);

        // 解決できていない行は transcript を持たないまま往復する
        // （「まだ解決していない」を保存の形で表せる ＝ 次の起動で解決し直せる）
        std::fs::write(temp.path(), r#"{"sessions":[{"session_id":"s"}]}"#).unwrap();
        assert_eq!(temp.store().list()[0].transcript, None);
        std::fs::write(
            temp.path(),
            r#"{"sessions":[{"session_id":"s","transcript":""}]}"#,
        )
        .unwrap();
        assert_eq!(temp.store().list()[0].transcript, None, "an empty path is not a resolution");
    }

    /// **行は表示名も state も持たない。** 保存されるキーはここに並ぶものだけで、
    /// どちらかが戻ってきたらこのテストが落ちる（正本が 2 つに割れない）。
    ///
    /// state を持たせていた頃の実データでは、保管と hook が食い違ったうえ
    /// **どちらが新しいかが行ごとに逆**だった（保管 `blocked` / hook `stopped` と、
    /// 保管 `stopped` / hook `blocked` が同じファイルに並んだ）。
    /// 保存する場所が無くなった今、その食い違いは表現できない
    #[test]
    fn a_row_never_stores_a_display_name_or_a_state() {
        let temp = TempStore::new("a_row_never_stores_a_display_name_or_a_state");
        temp.store().store(&[row("s", "C:\\dev\\app", 1)]);
        let text = std::fs::read_to_string(temp.path()).unwrap();
        assert!(!text.contains(r#""title""#), "the row stores a display name: {text}");
        assert!(!text.contains("title_source"), "the row stores a title source: {text}");
        assert!(!text.contains("last_state"), "the row stores a state: {text}");

        // 保管に残っていた state は読みでも拾わない（古い保管ファイルから復活しない）
        std::fs::write(
            temp.path(),
            r#"{"sessions":[{"session_id":"s","last_state":"blocked"}]}"#,
        )
        .unwrap();
        assert_eq!(
            temp.store().list(),
            [SessionRow {
                created_at: 0,
                updated_at: 0,
                last_opened_at: 0,
                // 0.11 以前の claude 行として読まれる（[`conversation_of`]）
                conversation: Conversation::Observed("s".to_string()),
                ..SessionRow::new(SessionId::new("s"), "", 0)
            }],
            "a state stored by an older build came back"
        );
    }

    /// **0.11 以前の行が会話を失わない。**
    ///
    /// 当時は「行 ID ＝ claude の会話 ID」で、会話 ID を別に持つのは codex の行
    /// （`agent_id`）だけだった。前提のまま読むと claude の既存行が会話を失い、
    /// transcript が引けず名前が `new session` へ戻り、再開もできなくなる。
    ///
    /// **新しい形式の「まだ分からない」と混ざらない**ことも同時に固定する:
    /// 区別できるのは `conversation` キーを空文字でも必ず書いているからで、
    /// 書かない実装に戻すと新しい claude 行が行 ID を会話として名乗り始める
    #[test]
    fn rows_written_before_the_row_id_was_split_keep_their_conversation() {
        let temp = TempStore::new("rows_written_before_the_row_id_was_split");
        let conversation = |text: &str| {
            std::fs::write(temp.path(), format!(r#"{{"sessions":[{text}]}}"#)).unwrap();
            temp.store().list()[0].conversation.clone()
        };
        // 0.11 以前: claude の行は会話 ID を持たない ＝ 行 ID がそれだった
        assert_eq!(
            conversation(r#"{"session_id":"legacy-claude"}"#),
            Conversation::Observed("legacy-claude".to_string())
        );
        // 0.11 以前: codex の行だけが `agent_id` を持っていた
        assert_eq!(
            conversation(r#"{"session_id":"row","kind":"codex","agent_id":"cx-1"}"#),
            Conversation::Observed("cx-1".to_string())
        );
        // 0.11 以前: 会話 ID を取れていない codex の行（当時も再開できなかった）
        assert_eq!(conversation(r#"{"session_id":"row","kind":"codex"}"#), Conversation::Unknown);
        // 今の形式: 空文字は「まだ分からない」（行 ID を会話に流用しない）
        assert_eq!(
            conversation(r#"{"session_id":"row","conversation":""}"#),
            Conversation::Unknown,
            "a new-format row fell through to the legacy backfill"
        );
        assert_eq!(
            conversation(r#"{"session_id":"row","conversation":"conv-1","agent_id":"stale"}"#),
            Conversation::Observed("conv-1".to_string()),
            "the legacy key won over the current one"
        );
    }

    /// **保存されるのは確かめた会話だけ。** 渡しただけの ID（[`Conversation::Assigned`]）は
    /// 次の起動では何も指さない（その会話は 1 ターンも終わっていない）ので、
    /// 残すと再起動後に存在しない会話を再開しに行く
    #[test]
    fn only_an_observed_conversation_is_stored() {
        let temp = TempStore::new("only_an_observed_conversation_is_stored");
        let round_trip = |conversation: Conversation| {
            temp.store().store(&[SessionRow {
                conversation,
                ..SessionRow::new(SessionId::new("s"), "C:\\dev\\app", 1)
            }]);
            temp.store().list()[0].conversation.clone()
        };
        assert_eq!(
            round_trip(Conversation::Observed("conv-1".to_string())),
            Conversation::Observed("conv-1".to_string())
        );
        assert_eq!(round_trip(Conversation::Assigned("conv-2".to_string())), Conversation::Unknown);
        assert_eq!(round_trip(Conversation::Unknown), Conversation::Unknown);
    }

    /// **確かめ済みの会話を渡し直しても格を下げない。** 下げると、hook が名乗り
    /// 直すまでの数秒だけその行が「再開できない行」に見える
    #[test]
    fn assigning_the_conversation_that_is_already_observed_changes_nothing() {
        let mut conversation = Conversation::Observed("conv-1".to_string());
        conversation.assign(Some("conv-1".to_string()));
        assert_eq!(conversation, Conversation::Observed("conv-1".to_string()));

        // 別の会話を渡したら差し替わる（確かめ直しは hook が受け持つ）
        conversation.assign(Some("conv-2".to_string()));
        assert_eq!(conversation, Conversation::Assigned("conv-2".to_string()));
        assert_eq!(conversation.id(), Some("conv-2"));
        assert_eq!(conversation.observed(), None, "an unconfirmed id offered itself for resume");

        // 何も渡さない起動（codex の新規・ピッカー）は会話を持たない
        conversation.assign(None);
        assert_eq!(conversation, Conversation::Unknown);

        // hook が名乗ったら Observed へ。**変わった回だけ true**
        assert!(conversation.observe("conv-3"));
        assert!(!conversation.observe("conv-3"), "reported a change that did not happen");
        assert_eq!(conversation.observed(), Some("conv-3"));
    }

    /// 壊れた / 想定外の形でも読みは失敗しない（＝起動が止まらない）。
    /// **identity を持たない行だけは捨てる**（マージのキーが無く、残しても何も指せない）
    #[test]
    fn reads_tolerate_missing_broken_and_unexpected_shapes() {
        let temp = TempStore::new("reads_tolerate_missing_broken_and_unexpected_shapes");
        let cases = [
            ("missing", None),
            ("empty", Some("")),
            ("broken", Some(r#"{"sessions":[{"session_id":"s"}"#)),
            ("not-object", Some("[1,2,3]")),
            ("no-key", Some(r#"{"other":1}"#)),
            ("not-array", Some(r#"{"sessions":"nope"}"#)),
            ("no-id", Some(r#"{"sessions":[{"cwd":"C:\\dev"},{"session_id":""}]}"#)),
            ("wrong-types", Some(r#"{"sessions":[{"session_id":7,"cwd":[]}]}"#)),
        ];
        for (name, contents) in cases {
            match contents {
                Some(text) => std::fs::write(temp.path(), text).unwrap(),
                None => {
                    let _ = std::fs::remove_file(temp.path());
                }
            }
            assert!(temp.store().list().is_empty(), "did not become empty for {name}");
        }
        // 型が違う項目は既定値として読む（行そのものは残す）
        std::fs::write(
            temp.path(),
            r#"{"sessions":[{"session_id":"s","pinned":"yes","updated_at":"soon"}]}"#,
        )
        .unwrap();
        let rows = temp.store().list();
        assert_eq!(ids(&rows), ["s"], "dropped a row that has an identity");
        assert!(!rows[0].pinned);
        assert_eq!(rows[0].updated_at, 0);
    }

    /// **書き込みはロックの下でしか起きない。** 別インスタンスが保管を書いている間は
    /// 有界時間で諦め、ディスクを動かさない（部分的に書いた状態を残さない）
    #[test]
    fn writes_take_the_store_lock_and_give_up_in_bounded_time() {
        let temp = TempStore::new("writes_take_the_store_lock_and_give_up_in_bounded_time");
        let store = temp.store();
        store.store(&[row("a", "C:\\dev\\a", 1)]);
        let before = std::fs::read(temp.path()).unwrap();

        // 別インスタンス相当の保持者（mkdir されたばかりなので stale ではない）
        let held = Lock::acquire(&store.store_lock(), Duration::ZERO, LOCK_STALE).unwrap();
        let short = temp.store_with_short_wait();
        let started = Instant::now();
        let returned = short.store(&[row("a", "C:\\dev\\a", 1), row("b", "C:\\dev\\b", 2)]);
        let waited = started.elapsed();
        drop(held);

        assert!(waited < Duration::from_secs(5), "wait was not bounded: {waited:?}");
        assert_eq!(
            std::fs::read(temp.path()).unwrap(),
            before,
            "wrote to the store despite not holding the lock"
        );
        assert_eq!(
            ids(&returned),
            ["a", "b"],
            "when the write fails, returns the user's list unchanged (does not roll back the screen)"
        );

        // 解放後は通常どおり書ける（＝ロックが理由で壊れているわけではない）
        assert_eq!(ids(&short.store(&[row("a", "C:\\dev\\a", 1), row("b", "C:\\dev\\b", 2)])), ["a", "b"]);
        assert!(!store.store_lock().exists(), "left the store file's lock behind");
    }

    /// **書けなかったら次のマージの基準を進めない。**
    ///
    /// 進めてしまうと、削除した行がディスクには残っているのに基準からは消え、
    /// 次の保存で [`merge_sessions`] が「他インスタンスが作った行」と分類して
    /// **復活させる**
    #[test]
    fn a_failed_write_keeps_the_baseline_and_the_removal() {
        let temp = TempStore::new("a_failed_write_keeps_the_baseline_and_the_removal");
        let store = temp.store_with_short_wait();
        store.store(&[row("p", "C:\\dev\\p", 1), row("q", "C:\\dev\\q", 1)]);

        // 書けない状態（別インスタンスが保管を書いている）で削除を保存する
        let held = Lock::acquire(&store.store_lock(), Duration::ZERO, LOCK_STALE).unwrap();
        let next = [row("q", "C:\\dev\\q", 1)]; // P を削除した
        assert_eq!(ids(&store.store(&next)), ["q"], "the user's action got rolled back from the screen");
        drop(held);

        // 次の保存は書ける。P は基準に居るので「このインスタンスが削除した」と読める
        assert_eq!(ids(&store.store(&next)), ["q"], "deleted row came back");
        assert_eq!(ids(&temp.store().list()), ["q"], "deletion did not land on disk");
    }

    /// **保存はディスクを落ち着かせる**（同じ状態で 2 度保存してもディスクが動かない）。
    /// 基準も戻り値も「実際に書いた内容」になるので、取り込んだ他インスタンスの行が
    /// 次の保存で「自分が削除した」と読まれない
    #[test]
    fn a_second_save_of_the_same_state_leaves_the_disk_unchanged() {
        let temp = TempStore::new("a_second_save_of_the_same_state_leaves_the_disk_unchanged");
        let store = temp.store();
        // 他インスタンスが起こしたセッションが既にディスクに居る状態
        temp.store().store(&[row("from-b", "C:\\dev\\from-b", 5)]);

        let first = store.store(&[row("mine", "C:\\dev\\mine", 1)]);
        assert_eq!(ids(&first), ["mine", "from-b"]);
        let second = store.store(&first);
        assert_eq!(second, first, "list gets rewritten on every save");
        assert_eq!(temp.store().list(), first, "disk content differs from the returned value");
    }

    /// 書き込みは tmp → rename（[`write_json_atomically`]）。
    /// **書きかけの `.tmp` を残さない**（次の読み手が中途の JSON を拾わない）
    #[test]
    fn writes_land_atomically_without_leaving_a_tmp() {
        let temp = TempStore::new("writes_land_atomically_without_leaving_a_tmp");
        temp.store().store(&[row("a", "C:\\dev\\a", 1)]);

        // tmp 名はインスタンスごとに一意なので、名前を組み立てずに走査で見る
        let leftovers: Vec<_> = std::fs::read_dir(temp.0.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover partial tmp file remains: {leftovers:?}");
        // 置いてあるのは完全な JSON（rename で丸ごと差し替わっている）
        assert_eq!(ids(&temp.store().list()), ["a"]);
    }

    /// rename の前に死んだプロセスが残した `.tmp` は起動時に回収する。
    /// 消すのは自分たちが付ける形の名前で、かつ十分に古いものだけ
    /// （書いている最中の別インスタンスの tmp を消さない）
    #[test]
    fn leftover_tmp_files_are_reclaimed_at_startup() {
        assert!(is_leftover_tmp("sessions.json.1234-0.tmp", "sessions.json"));
        assert!(!is_leftover_tmp("sessions.json.tmp", "sessions.json"));
        assert!(!is_leftover_tmp("sessions.json.1234-0.tmp", "state.json"));

        let temp = TempStore::new("leftover_tmp_files_are_reclaimed_at_startup");
        let old = temp.path().with_file_name("sessions.json.4242-7.tmp");
        let fresh = temp.path().with_file_name("sessions.json.4243-0.tmp");
        let other = temp.path().with_file_name("something-else.tmp");
        for path in [&old, &fresh, &other] {
            std::fs::write(path, "{}").unwrap();
        }
        // 古い側だけ mtime を閾値の外へ動かす（経過を待たずに固定する）
        let handle = std::fs::File::options().write(true).open(&old).unwrap();
        handle
            .set_times(std::fs::FileTimes::new().set_modified(
                std::time::SystemTime::now() - TMP_KEEP - Duration::from_secs(60),
            ))
            .unwrap();
        drop(handle);

        // 回収の実体は lib 側の 1 実装（起動列は `reap_startup_leftovers` が
        // 同じ関数を通る）
        ccdesk::reap_leftover_tmp(&temp.path());

        assert!(!old.exists(), "did not reclaim the old tmp");
        assert!(fresh.exists(), "removed a tmp that might still be in progress");
        assert!(other.exists(), "removed an unrelated tmp");
    }
}
