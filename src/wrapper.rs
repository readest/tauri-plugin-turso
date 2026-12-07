use futures::lock::Mutex;
use indexmap::IndexMap;
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use turso::{Builder as TursoBuilder, Connection, Database, Value};

use crate::decode;
use crate::error::Error;
use crate::models::{BlobPart, EncryptionConfig, QueryResult};

/// A wrapper around turso connection
pub struct DbConnection {
    conn: Connection,
    #[allow(dead_code)]
    db: Database,
    /// The database file's directory (none in memory): `write_blob_file`
    /// paths resolve against it.
    dir: Option<PathBuf>,
    /// turso forbids concurrent use of a single connection: its SDK returns
    /// `Misuse("concurrent use forbidden")` when two operations drive the same
    /// connection at once. Tauri dispatches each command onto its multi-threaded
    /// async runtime, so overlapping execute/select/batch calls for one DB path
    /// (they share a single `Arc<DbConnection>`) would race. Serialize every
    /// operation behind this async mutex; it also keeps `batch`'s BEGIN/COMMIT
    /// atomic against interleaved writes and pins `last_insert_rowid` to the
    /// `execute` that produced it.
    op_lock: Mutex<()>,
}

impl DbConnection {
    /// Connect to a turso/SQLite database (local only).
    pub async fn connect(
        path: &str,
        encryption: Option<EncryptionConfig>,
        base_path: PathBuf,
        experimental: &[String],
    ) -> Result<Self, Error> {
        let full_path = Self::resolve_local_path(path, &base_path)?;
        let path_str = full_path.to_string_lossy().to_string();
        let dir = if path_str == ":memory:" {
            None
        } else {
            full_path.parent().map(Path::to_path_buf)
        };

        #[allow(unused_mut)]
        let mut builder = TursoBuilder::new_local(&path_str);

        for feature in experimental {
            match feature.as_str() {
                "index_method" => builder = builder.experimental_index_method(true),
                "encryption" => builder = builder.experimental_encryption(true),
                "triggers" => builder = builder.experimental_triggers(true),
                "attach" => builder = builder.experimental_attach(true),
                "custom_types" => builder = builder.experimental_custom_types(true),
                "materialized_views" => builder = builder.experimental_materialized_views(true),
                _ => {}
            }
        }

        #[cfg(feature = "encryption")]
        if let Some(config) = encryption {
            builder = builder
                .experimental_encryption(true)
                .with_encryption(config.into());
        }
        #[cfg(not(feature = "encryption"))]
        if encryption.is_some() {
            return Err(Error::InvalidDbUrl(
                "encryption feature is not enabled — rebuild with the `encryption` feature".into(),
            ));
        }

        let db = builder.build().await?;
        let conn = db.connect()?;
        Ok(Self {
            conn,
            db,
            dir,
            op_lock: Mutex::new(()),
        })
    }

    fn resolve_local_path(path: &str, base_path: &Path) -> Result<PathBuf, Error> {
        let db_path = path.strip_prefix("sqlite:").unwrap_or(path);

        if db_path == ":memory:" {
            return Ok(PathBuf::from(":memory:"));
        }

        if PathBuf::from(db_path).is_absolute() {
            return Ok(PathBuf::from(db_path));
        }

        // Normalise away `..` so a path can't escape base_path
        let joined = base_path.join(db_path);
        let normalised = joined.components().fold(PathBuf::new(), |mut acc, c| {
            match c {
                Component::ParentDir => {
                    acc.pop();
                }
                Component::CurDir => {}
                _ => acc.push(c),
            }
            acc
        });

        if !normalised.starts_with(base_path) {
            return Err(Error::InvalidDbUrl(format!(
                "path '{}' escapes the base directory",
                db_path
            )));
        }

        Ok(normalised)
    }

    // ── public API ───────────────────────────────────────────────────────────

    /// Execute a query that doesn't return rows
    pub async fn execute(&self, query: &str, values: Vec<JsonValue>) -> Result<QueryResult, Error> {
        let _op = self.op_lock.lock().await;
        let params = json_to_params(values);
        let rows_affected = self.conn.execute(query, params).await?;

        Ok(QueryResult {
            rows_affected,
            last_insert_id: self.conn.last_insert_rowid(),
        })
    }

    /// Execute a query that returns rows
    pub async fn select(
        &self,
        query: &str,
        values: Vec<JsonValue>,
    ) -> Result<Vec<IndexMap<String, JsonValue>>, Error> {
        let _op = self.op_lock.lock().await;
        let params = json_to_params(values);
        let mut rows = self.conn.query(query, params).await?;

        let column_count = rows.column_count();
        let column_names: Vec<String> = (0..column_count)
            .map(|i| rows.column_name(i))
            .collect::<Result<Vec<_>, _>>()?;

        let mut results = Vec::new();

        while let Some(row) = rows.next().await? {
            let mut map = IndexMap::new();
            for (i, name) in column_names.iter().enumerate() {
                let value = decode::to_json(&row, i)?;
                map.insert(name.clone(), value);
            }
            results.push(map);
        }

        Ok(results)
    }

    /// Execute multiple SQL statements atomically inside a transaction.
    pub async fn batch(&self, queries: Vec<String>) -> Result<(), Error> {
        let _op = self.op_lock.lock().await;
        self.conn.execute("BEGIN", ()).await?;
        for query in &queries {
            if let Err(e) = self.conn.execute(query.as_str(), ()).await {
                let _ = self.conn.execute("ROLLBACK", ()).await;
                return Err(Error::Turso(e));
            }
        }
        if let Err(e) = self.conn.execute("COMMIT", ()).await {
            let _ = self.conn.execute("ROLLBACK", ()).await;
            return Err(Error::Turso(e));
        }
        Ok(())
    }

    /// Writes `parts` in order to `path`, relative to the database's
    /// directory, replacing the file, and returns each part's length. The
    /// bytes stay on this side of the IPC bridge, which on Android carries a
    /// BLOB as one JSON number per byte.
    pub async fn write_blob_file(
        &self,
        roots: &[PathBuf],
        path: &str,
        parts: Vec<BlobPart>,
    ) -> Result<Vec<u64>, Error> {
        let mut file = std::fs::File::create(self.beside(roots, path)?)?;
        let mut lengths = Vec::with_capacity(parts.len());
        for part in parts {
            let bytes = match part {
                BlobPart::Query { query, values } => self.select_blob(&query, values).await?,
                BlobPart::Range {
                    path,
                    offset,
                    length,
                } => {
                    let mut source = std::fs::File::open(self.beside(roots, &path)?)?;
                    source.seek(SeekFrom::Start(offset))?;
                    let mut bytes = vec![0; length as usize];
                    source.read_exact(&mut bytes)?;
                    bytes
                }
            };
            file.write_all(&bytes)?;
            lengths.push(bytes.len() as u64);
        }
        Ok(lengths)
    }

    /// The BLOB in the first column of the query's first row.
    async fn select_blob(&self, query: &str, values: Vec<JsonValue>) -> Result<Vec<u8>, Error> {
        let _op = self.op_lock.lock().await;
        let mut rows = self.conn.query(query, json_to_params(values)).await?;
        match rows.next().await? {
            Some(row) => match row.get_value(0)? {
                Value::Blob(bytes) => Ok(bytes),
                _ => Err(Error::UnsupportedDatatype("expected a BLOB".into())),
            },
            None => Err(Error::UnsupportedDatatype(
                "expected a BLOB, got no row".into(),
            )),
        }
    }

    /// `path` inside the database's directory. Only plain relative paths:
    /// no `..`, root or drive prefix.
    /// `path` in the database's directory, refused unless it resolves,
    /// through any symlink, inside one of `roots`.
    fn beside(&self, roots: &[PathBuf], path: &str) -> Result<PathBuf, Error> {
        let dir = self.dir.as_ref().ok_or_else(|| {
            Error::OperationNotSupported("an in-memory database has no directory".into())
        })?;
        let relative = Path::new(path);
        if path.is_empty()
            || !relative
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
        {
            return Err(Error::InvalidPath(format!(
                "'{path}' must stay inside the database directory"
            )));
        }
        let full = dir.join(relative);
        // The file itself if it exists (a dangling symlink fails here), else
        // the directory it would be created in.
        let real = if full.symlink_metadata().is_ok() {
            full.canonicalize()?
        } else {
            full.parent().unwrap_or(dir).canonicalize()?
        };
        if !roots
            .iter()
            .filter_map(|root| root.canonicalize().ok())
            .any(|root| real.starts_with(root))
        {
            return Err(Error::InvalidPath(format!(
                "'{path}' is outside the app's directories"
            )));
        }
        Ok(full)
    }

    pub async fn close(&self) {
        // turso connections are cleaned up on drop; no explicit close needed.
    }
}

/// Convert JSON values to a Vec<Value> for turso params (Vec<Value> implements IntoParams).
fn json_to_params(values: Vec<JsonValue>) -> Vec<Value> {
    values.into_iter().map(json_to_turso_value).collect()
}

fn json_to_turso_value(v: JsonValue) -> Value {
    match v {
        JsonValue::Null => Value::Null,
        JsonValue::Bool(b) => Value::Integer(if b { 1 } else { 0 }),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Integer(i)
            } else if let Some(f) = n.as_f64() {
                Value::Real(f)
            } else {
                Value::Null
            }
        }
        JsonValue::String(s) => Value::Text(s),
        JsonValue::Array(ref arr) => {
            if arr.iter().all(|v| v.is_number()) {
                let bytes: Vec<u8> = arr
                    .iter()
                    .filter_map(|v| v.as_u64().map(|n| n as u8))
                    .collect();
                Value::Blob(bytes)
            } else {
                Value::Text(v.to_string())
            }
        }
        JsonValue::Object(_) => Value::Text(v.to_string()),
    }
}

/// Database instances holder
pub struct DbInstances(pub Arc<Mutex<HashMap<String, Arc<DbConnection>>>>);

impl Default for DbInstances {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(HashMap::new())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// An on-disk database in a fresh temp dir, with a `packs/` folder beside it.
    async fn disk_conn(name: &str) -> (Arc<DbConnection>, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("turso-blob-file-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("packs")).expect("create packs dir");
        let db_path = dir.join("cache.db");
        let conn = DbConnection::connect(db_path.to_str().unwrap(), None, dir.clone(), &[])
            .await
            .expect("open db");
        conn.execute(
            "CREATE TABLE entries (key TEXT PRIMARY KEY, audio BLOB)",
            vec![],
        )
        .await
        .expect("create table");
        (Arc::new(conn), dir)
    }

    fn audio_of(key: &str) -> BlobPart {
        BlobPart::Query {
            query: "SELECT audio FROM entries WHERE key = ?".into(),
            values: vec![json!(key)],
        }
    }

    #[tokio::test]
    async fn write_blob_file_concatenates_blobs_and_file_ranges() {
        let (conn, dir) = disk_conn("concat").await;
        for (key, audio) in [("a", json!([1, 2, 3])), ("b", json!([4, 5]))] {
            conn.execute("INSERT INTO entries VALUES (?, ?)", vec![json!(key), audio])
                .await
                .expect("insert");
        }
        std::fs::write(dir.join("packs/old.mp3"), [9, 8, 7, 6]).expect("write old pack");

        let parts = vec![
            audio_of("a"),
            BlobPart::Range {
                path: "packs/old.mp3".into(),
                offset: 1,
                length: 2,
            },
            audio_of("b"),
            audio_of("a"),
        ];
        let lengths = conn
            .write_blob_file(std::slice::from_ref(&dir), "packs/tmp-new.mp3", parts)
            .await
            .expect("write blob file");

        assert_eq!(lengths, vec![3, 2, 2, 3]);
        assert_eq!(
            std::fs::read(dir.join("packs/tmp-new.mp3")).expect("read pack"),
            vec![1, 2, 3, 8, 7, 4, 5, 1, 2, 3]
        );
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[tokio::test]
    async fn write_blob_file_stays_inside_the_database_directory() {
        let (conn, dir) = disk_conn("confine").await;
        for path in [
            "../escape.mp3",
            "packs/../../escape.mp3",
            "/tmp/escape.mp3",
            "",
        ] {
            assert!(
                conn.write_blob_file(std::slice::from_ref(&dir), path, vec![])
                    .await
                    .is_err(),
                "wrote to {path:?}"
            );
        }
        let outside = BlobPart::Range {
            path: "../cache.db".into(),
            offset: 0,
            length: 1,
        };
        assert!(conn
            .write_blob_file(std::slice::from_ref(&dir), "packs/x.mp3", vec![outside])
            .await
            .is_err());
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[tokio::test]
    async fn write_blob_file_refuses_a_database_outside_the_app_directories() {
        // `load` takes any absolute path, so the database itself may sit
        // anywhere; only the app's own directories may be written.
        let (conn, dir) = disk_conn("outside-roots").await;
        let root = dir.join("packs");
        assert!(conn
            .write_blob_file(&[root], "x.mp3", vec![])
            .await
            .is_err());
        assert!(!dir.join("x.mp3").exists());
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_blob_file_does_not_follow_a_symlink_out_of_the_app_directories() {
        use std::os::unix::fs::symlink;
        let (conn, dir) = disk_conn("symlink").await;
        let outside = dir.with_extension("outside");
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).expect("create outside dir");
        std::fs::write(outside.join("secret.mp3"), [1, 2, 3]).expect("write outside file");
        symlink(&outside, dir.join("packs/out")).expect("dir symlink");
        symlink(outside.join("secret.mp3"), dir.join("packs/secret.mp3")).expect("file symlink");
        symlink(outside.join("new.mp3"), dir.join("packs/dangling.mp3")).expect("dangling symlink");
        let roots = [dir.clone()];

        for path in ["packs/out/x.mp3", "packs/secret.mp3", "packs/dangling.mp3"] {
            assert!(
                conn.write_blob_file(&roots, path, vec![]).await.is_err(),
                "wrote through {path:?}"
            );
        }
        let read_out = BlobPart::Range {
            path: "packs/secret.mp3".into(),
            offset: 0,
            length: 1,
        };
        assert!(conn
            .write_blob_file(&roots, "packs/x.mp3", vec![read_out])
            .await
            .is_err());
        assert!(!outside.join("x.mp3").exists() && !outside.join("new.mp3").exists());
        assert_eq!(
            std::fs::read(outside.join("secret.mp3")).unwrap(),
            vec![1, 2, 3]
        );
        std::fs::remove_dir_all(&outside).expect("clean up outside");
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[tokio::test]
    async fn write_blob_file_fails_on_a_missing_blob_or_a_short_range() {
        let (conn, dir) = disk_conn("missing").await;
        conn.execute("INSERT INTO entries VALUES (?, NULL)", vec![json!("null")])
            .await
            .expect("insert");
        std::fs::write(dir.join("packs/old.mp3"), [1, 2]).expect("write old pack");
        let short = BlobPart::Range {
            path: "packs/old.mp3".into(),
            offset: 1,
            length: 5,
        };
        for part in [audio_of("null"), audio_of("absent"), short] {
            assert!(conn
                .write_blob_file(std::slice::from_ref(&dir), "packs/x.mp3", vec![part])
                .await
                .is_err());
        }
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    async fn memory_conn() -> Arc<DbConnection> {
        // base_path is only consulted for on-disk relative paths; ":memory:"
        // bypasses it, so any dir works here.
        let conn = DbConnection::connect(":memory:", None, std::env::temp_dir(), &[])
            .await
            .expect("open in-memory db");
        Arc::new(conn)
    }

    /// Reproduces the "concurrent use forbidden" crash: Tauri runs each command on
    /// its multi-threaded async runtime, so overlapping execute/select calls for
    /// one DB drive the same `turso::Connection` at once. turso's per-connection
    /// guard then rejects the loser. Every operation must succeed instead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn concurrent_ops_on_one_connection_do_not_collide() {
        let conn = memory_conn().await;
        conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)", vec![])
            .await
            .expect("create table");

        let mut handles = Vec::new();
        for i in 0..64 {
            let writer = conn.clone();
            handles.push(tokio::spawn(async move {
                writer
                    .execute("INSERT INTO t (v) VALUES (?)", vec![json!(i)])
                    .await
                    .map(|_| ())
            }));
            let reader = conn.clone();
            handles.push(tokio::spawn(async move {
                reader
                    .select("SELECT COUNT(*) AS n FROM t", vec![])
                    .await
                    .map(|_| ())
            }));
        }

        for handle in handles {
            handle
                .await
                .expect("task panicked")
                .expect("operation must not hit turso's concurrent-use guard");
        }

        let rows = conn
            .select("SELECT COUNT(*) AS n FROM t", vec![])
            .await
            .expect("final count");
        assert_eq!(rows[0]["n"], json!(64));
    }
}
