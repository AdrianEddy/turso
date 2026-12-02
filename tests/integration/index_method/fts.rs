use turso_core::index_method::fts::FtsIndexAttachment;
use turso_core::index_method::IndexMethodConfiguration;
use turso_core::schema::IndexColumn;
use turso_core::security::roles::SessionRole;
use turso_core::sync::Arc;
use turso_core::CollationSeq;
use turso_core::Connection;
use turso_core::LimboError;
use turso_core::Value;
use turso_sqlite::SqliteDialect;

/// 25 documents inserted by one statement, so the index holds them in one segment in id order:
/// ids 1 to 20 match 'hello' and the rest do not, and every match is in category 0 but the last,
/// id 20, in category 1.
fn documents_in_categories() -> Arc<Connection> {
    let db = turso_core::Database::open(
        Arc::new(turso_core::MemoryIO::new()),
        ":memory:",
        turso_core::OpenOptions::new(Arc::new(SqliteDialect))
            .db_opts(turso_core::DatabaseOpts::default().with_index_method(true)),
    )
    .unwrap();
    let conn = db
        .connect(turso_core::ConnectOpts::new(SessionRole::Superuser))
        .unwrap();
    conn.execute("CREATE TABLE docs(id INTEGER PRIMARY KEY, body TEXT, cat INTEGER)")
        .unwrap();
    conn.execute("CREATE INDEX docs_fts ON docs USING fts(body)")
        .unwrap();
    let rows: Vec<String> = (1..=25i64)
        .map(|id| {
            let body = if id <= 20 {
                "hello ".repeat((id % 3 + 1) as usize) + "world"
            } else {
                "goodbye world".to_string()
            };
            format!("({id}, '{body}', {})", i64::from(id == 20))
        })
        .collect();
    conn.execute(format!("INSERT INTO docs VALUES {}", rows.join(", ")))
        .unwrap();
    conn
}

fn collected(conn: &Arc<Connection>, sql: &str) -> Vec<Vec<Value>> {
    conn.prepare(sql).unwrap().run_collect_rows().unwrap()
}

/// An FTS pattern with LIMIT applies the LIMIT to the matches it gives out, so it cannot serve a
/// query whose aggregate or DISTINCT comes before the LIMIT: the aggregate counts every match, and
/// the DISTINCT keeps every category, with or without `ORDER BY id`. Joined with a table of one
/// row, the queries return the same rows through the planner for joins.
#[test]
fn fts_limit_applies_after_aggregates_and_distinct() {
    let conn = documents_in_categories();
    conn.execute("CREATE TABLE one(x)").unwrap();
    conn.execute("INSERT INTO one VALUES (1)").unwrap();
    for tables in ["docs", "docs CROSS JOIN one"] {
        let matching = format!("FROM {tables} WHERE fts_match(body, 'hello')");
        assert_eq!(
            collected(&conn, &format!("SELECT count(*) {matching} LIMIT 5")),
            vec![vec![Value::from_i64(20)]],
            "{tables}"
        );
        for order_by in ["", "ORDER BY id"] {
            let mut categories = collected(
                &conn,
                &format!("SELECT DISTINCT cat {matching} {order_by} LIMIT 2"),
            );
            categories.sort_by_key(|row| row[0].as_int());
            assert_eq!(
                categories,
                vec![vec![Value::from_i64(0)], vec![Value::from_i64(1)]],
                "{tables} {order_by}"
            );
        }
    }
}

/// Nine documents inserted by one statement, mentioning 'hello' once, twice or three times, so
/// their FTS scores take three values.
fn scored_documents() -> Arc<Connection> {
    let db = turso_core::Database::open(
        Arc::new(turso_core::MemoryIO::new()),
        ":memory:",
        turso_core::OpenOptions::new(Arc::new(SqliteDialect))
            .db_opts(turso_core::DatabaseOpts::default().with_index_method(true)),
    )
    .unwrap();
    let conn = db
        .connect(turso_core::ConnectOpts::new(SessionRole::Superuser))
        .unwrap();
    conn.execute("CREATE TABLE notes(id INTEGER PRIMARY KEY, body TEXT)")
        .unwrap();
    conn.execute("CREATE INDEX notes_fts ON notes USING fts(body)")
        .unwrap();
    let rows: Vec<String> = (1..=9i64)
        .map(|id| format!("({id}, '{}world')", "hello ".repeat((id % 3 + 1) as usize)))
        .collect();
    conn.execute(format!("INSERT INTO notes VALUES {}", rows.join(", ")))
        .unwrap();
    conn
}

fn rows_of(conn: &Arc<Connection>, sql: &str) -> Vec<Vec<Value>> {
    conn.prepare(sql).unwrap().run_collect_rows().unwrap()
}

/// The score the FTS index provides for a query is a computed value with no column collation, so
/// a DISTINCT, a compound SELECT and an IN subquery over it plan and run.
#[test]
fn fts_score_from_the_index_has_no_column_collation() {
    let conn = scored_documents();
    let score = "fts_score(body, 'hello')";
    let matching = "FROM notes WHERE fts_match(body, 'hello')";
    assert_eq!(
        rows_of(&conn, &format!("SELECT DISTINCT {score} {matching}")).len(),
        3
    );
    assert_eq!(
        rows_of(
            &conn,
            &format!("SELECT {score} {matching} UNION SELECT {score} {matching}")
        )
        .len(),
        3
    );
    assert_eq!(
        rows_of(
            &conn,
            &format!(
                "SELECT count(*) FROM (SELECT {score} AS s {matching}) WHERE s IN (SELECT {score} {matching})"
            )
        ),
        vec![vec![Value::from_i64(9)]]
    );
}

#[test]
fn field_weights_reject_non_finite_and_non_positive_values() {
    let mut accepted = Vec::new();
    for weight in [
        "NaN",
        "nan",
        "+NaN",
        "-NaN",
        "inf",
        "+inf",
        "-inf",
        "Infinity",
        "+INFINITY",
        "-infinity",
        "1e39",
        "-1e39",
        "0",
        "-0",
        "-1",
        "1e-46",
    ] {
        let result = FtsIndexAttachment::new(
            &SqliteDialect,
            IndexMethodConfiguration {
                table_name: "w".to_string(),
                index_name: "wx".to_string(),
                columns: turso_core::alloc::vec![
                    IndexColumn::new("title", 0, CollationSeq::BINARY),
                    IndexColumn::new("body", 1, CollationSeq::BINARY)
                ],
                parameters: turso_core::HashMap::from_iter([(
                    "weights".to_string(),
                    Value::from_text(format!("title={weight},body=1")),
                )]),
            },
        );
        match result {
            Ok(_) => accepted.push(weight),
            Err(error) => assert!(
                matches!(error, LimboError::ParseError(_)),
                "{weight}: {error}"
            ),
        }
    }
    assert!(
        accepted.is_empty(),
        "accepted invalid weights: {accepted:?}"
    );
}

/// A LIMIT value that an FTS pattern cannot coerce to an integer is a datatype mismatch, as for a
/// plain LIMIT, and not a constraint error.
#[test]
fn fts_limit_that_is_not_an_integer_is_a_datatype_mismatch() {
    let conn = documents_in_categories();
    for sql in [
        "SELECT id FROM docs WHERE fts_match(body, 'hello') LIMIT 'abc'",
        "SELECT id FROM docs WHERE fts_match(body, 'hello') LIMIT 2.5",
    ] {
        let err = conn
            .prepare(sql)
            .unwrap()
            .run_collect_rows()
            .expect_err(sql);
        assert!(
            matches!(err, LimboError::DatatypeMismatch),
            "{sql}: expected a datatype mismatch, got {err:?}"
        );
    }
}

/// MATCH takes no ESCAPE clause. SQLite rejects `col MATCH 'q' ESCAPE 'z'`, so the rewrite to
/// fts_match() must not drop the ESCAPE and run the query.
#[test]
fn fts_match_with_escape_is_an_error() {
    let conn = documents_in_categories();
    for sql in [
        "SELECT id FROM docs WHERE body MATCH 'hello' ESCAPE 'z'",
        "SELECT id FROM docs WHERE body NOT MATCH 'hello' ESCAPE 'z'",
    ] {
        let err = conn.prepare(sql).expect_err(sql);
        assert!(
            matches!(&err, LimboError::ParseError(msg) if msg == "wrong number of arguments to function MATCH()"),
            "{sql}: expected a parse error, got {err:?}"
        );
    }
}

/// `PRAGMA fts_cache_size` is a setting of the database that every connection shares. It limits
/// the bytes of the segments that all FTS indexes of the database keep between statements. A
/// searcher stays cached only together with all its segments, so an index larger than the limit
/// is read from storage again by each query, with the same results.
#[cfg(feature = "test_helper")]
#[test]
fn fts_cache_size_bounds_retained_bytes() {
    let tmp_db = crate::common::TempDatabase::builder()
        .with_opts(turso_core::DatabaseOpts::new().with_index_method(true))
        .build();
    let conn = tmp_db.connect_limbo();
    let other = tmp_db.connect_limbo();
    conn.execute("PRAGMA fts_merge_threshold = 0").unwrap();
    table_in_segments(&conn, "docs", 4);
    table_in_segments(&conn, "notes", 2);
    let docs = fts_attachment(&conn, "docs");
    let notes = fts_attachment(&conn, "notes");
    assert_eq!(
        collected(&other, "PRAGMA fts_cache_size"),
        vec![vec![Value::from_i64(192 * 1024 * 1024)]]
    );
    assert!(other.execute("PRAGMA fts_cache_size = -1").is_err());

    // A statement prepared before the connection set the limit is prepared again when it runs:
    // it reads the current limit, and sets its own again.
    {
        let mut read = other.prepare("PRAGMA fts_cache_size").unwrap();
        let mut set = other.prepare("PRAGMA fts_cache_size = 1000").unwrap();
        other.execute("PRAGMA fts_cache_size = 2000").unwrap();
        assert_eq!(
            read.run_collect_rows().unwrap(),
            vec![vec![Value::from_i64(2000)]]
        );
        set.run_ignore_rows().unwrap();
        read.reset().unwrap();
        assert_eq!(
            read.run_collect_rows().unwrap(),
            vec![vec![Value::from_i64(1000)]]
        );
    }

    // Empty the cache, then read each index once: the cache keeps both.
    other.execute("PRAGMA fts_cache_size = 0").unwrap();
    other.execute("PRAGMA fts_cache_size = 201326592").unwrap();
    assert_eq!(count_matches(&conn, "docs"), 400);
    let docs_bytes = cache_stats(&docs).cached_bytes.unwrap();
    assert_eq!(count_matches(&conn, "notes"), 200);
    let notes_bytes = cache_stats(&notes).cached_bytes.unwrap() - docs_bytes;
    assert!(docs_bytes > notes_bytes && notes_bytes > 0);

    // Room for either index but not for both: each query keeps the index it read, within the
    // limit, and removes the other one's searcher.
    let limit = docs_bytes + notes_bytes / 2;
    other
        .execute(format!("PRAGMA fts_cache_size = {limit}"))
        .unwrap();
    assert_eq!(
        collected(&conn, "PRAGMA fts_cache_size"),
        vec![vec![Value::from_i64(limit as i64)]]
    );
    for _ in 0..2 {
        for (table, attachment, other_attachment, rows) in
            [("docs", &docs, &notes, 400), ("notes", &notes, &docs, 200)]
        {
            assert_eq!(count_matches(&conn, table), rows);
            let stats = cache_stats(attachment);
            assert!(stats.cached_bytes.unwrap() <= limit, "{table}");
            assert_eq!(stats.cached_connection_count, Some(1), "{table}");
            assert_eq!(
                cache_stats(other_attachment).cached_connection_count,
                Some(0),
                "{table}"
            );
        }
    }

    // Too small for one index: no searcher is cached, and each query loads segments again.
    let limit = docs_bytes - 1;
    other
        .execute(format!("PRAGMA fts_cache_size = {limit}"))
        .unwrap();
    let before = cache_stats(&docs);
    for _ in 0..3 {
        assert_eq!(count_matches(&conn, "docs"), 400);
    }
    let after = cache_stats(&docs);
    assert!(after.cached_bytes.unwrap() <= limit);
    assert_eq!(after.cached_connection_count, Some(0));
    assert!(
        after.cache_admission_rejections.unwrap() >= before.cache_admission_rejections.unwrap() + 3
    );
    assert!(after.full_snapshot_loads.unwrap() >= before.full_snapshot_loads.unwrap() + 3);

    // 0 keeps nothing, for every connection, new ones included.
    other.execute("PRAGMA fts_cache_size = 0").unwrap();
    assert_eq!(count_matches(&conn, "docs"), 400);
    assert_eq!(count_matches(&conn, "notes"), 200);
    let stats = cache_stats(&docs);
    assert_eq!(stats.cached_bytes, Some(0));
    assert_eq!(stats.cached_connection_count, Some(0));
    assert_eq!(cache_stats(&notes).cached_connection_count, Some(0));
    assert_eq!(
        collected(&tmp_db.connect_limbo(), "PRAGMA fts_cache_size"),
        vec![vec![Value::from_i64(0)]]
    );
}

/// `PRAGMA schema.fts_cache_size` reads and sets the limit of the named database: each database
/// has its own. Naming `temp` creates the temporary database of the connection first, as SQLite
/// opens it for any pragma that names it, so the limit is the one that its FTS indexes use, and
/// the main database keeps its own.
#[cfg(feature = "test_helper")]
#[test]
fn fts_cache_size_belongs_to_the_named_database() {
    let tmp_db = crate::common::TempDatabase::builder()
        .with_opts(
            turso_core::DatabaseOpts::new()
                .with_index_method(true)
                .with_attach(true),
        )
        .build();
    let conn = tmp_db.connect_limbo();
    let limit = |bytes: i64| vec![vec![Value::from_i64(bytes)]];
    let default = limit(192 * 1024 * 1024);

    assert!(!conn.has_temp_database());
    conn.execute("PRAGMA temp.fts_cache_size = 0").unwrap();
    assert!(conn.has_temp_database());
    assert_eq!(collected(&conn, "PRAGMA fts_cache_size"), default);
    assert_eq!(collected(&conn, "PRAGMA temp.fts_cache_size"), limit(0));
    assert_eq!(
        collected(&conn, "SELECT * FROM pragma_fts_cache_size('temp')"),
        limit(0)
    );

    // An FTS index of the temporary database keeps nothing in its cache.
    conn.execute("CREATE TEMP TABLE scratch(id INTEGER PRIMARY KEY, body TEXT)")
        .unwrap();
    conn.execute("CREATE INDEX temp.scratch_fts ON scratch USING fts(body)")
        .unwrap();
    conn.execute("INSERT INTO scratch VALUES (1, 'common word')")
        .unwrap();
    assert_eq!(count_matches(&conn, "scratch"), 1);
    assert_eq!(
        cache_stats(&temp_fts_attachment(&conn, "scratch")).cached_bytes,
        Some(0)
    );

    conn.execute("ATTACH ':memory:' AS aux").unwrap();
    conn.execute("PRAGMA aux.fts_cache_size = 1000").unwrap();
    assert_eq!(collected(&conn, "PRAGMA aux.fts_cache_size"), limit(1000));
    assert_eq!(
        collected(&conn, "SELECT * FROM pragma_fts_cache_size('aux')"),
        limit(1000)
    );
    assert_eq!(collected(&conn, "PRAGMA main.fts_cache_size"), default);
    assert_eq!(collected(&conn, "PRAGMA temp.fts_cache_size"), limit(0));
}

/// `DROP INDEX` removes the segments and searchers of the dropped index from the database's FTS
/// cache, and keeps those of the other indexes.
#[cfg(feature = "test_helper")]
#[test]
fn fts_drop_index_keeps_other_indexes_cached() {
    let tmp_db = crate::common::TempDatabase::builder()
        .with_opts(turso_core::DatabaseOpts::new().with_index_method(true))
        .build();
    let conn = tmp_db.connect_limbo();
    table_in_segments(&conn, "docs", 2);
    table_in_segments(&conn, "notes", 2);
    let docs = fts_attachment(&conn, "docs");
    let notes = fts_attachment(&conn, "notes");
    // Empty what the inserts cached, then read each index once.
    conn.execute("PRAGMA fts_cache_size = 0").unwrap();
    conn.execute("PRAGMA fts_cache_size = 201326592").unwrap();
    assert_eq!(count_matches(&conn, "docs"), 200);
    let docs_bytes = cache_stats(&docs).cached_bytes.unwrap();
    assert_eq!(count_matches(&conn, "notes"), 200);
    assert!(cache_stats(&notes).cached_bytes.unwrap() > docs_bytes);

    conn.execute("DROP INDEX notes_fts").unwrap();
    let stats = cache_stats(&docs);
    assert_eq!(stats.cached_bytes, Some(docs_bytes));
    assert_eq!(stats.cached_connection_count, Some(1));
    assert_eq!(cache_stats(&notes).cached_connection_count, Some(0));
    // The other index is still warm: its next query loads nothing.
    assert_eq!(count_matches(&conn, "docs"), 200);
    assert_eq!(
        cache_stats(&docs).full_snapshot_loads,
        stats.full_snapshot_loads
    );
}

/// `ALTER TABLE ... RENAME COLUMN` replaces the attachment of an FTS index, and the new attachment
/// keeps the cached segments of the index: its first query loads none, and `DROP INDEX` through
/// it removes them even before a query opens it.
#[cfg(feature = "test_helper")]
#[test]
fn fts_rename_column_keeps_the_index_cached() {
    let tmp_db = crate::common::TempDatabase::builder()
        .with_opts(turso_core::DatabaseOpts::new().with_index_method(true))
        .build();
    let conn = tmp_db.connect_limbo();
    table_in_segments(&conn, "docs", 2);
    table_in_segments(&conn, "notes", 2);
    conn.execute("PRAGMA fts_cache_size = 0").unwrap();
    conn.execute("PRAGMA fts_cache_size = 201326592").unwrap();
    assert_eq!(count_matches(&conn, "docs"), 200);
    let docs_bytes = cache_stats(&fts_attachment(&conn, "docs"))
        .cached_bytes
        .unwrap();
    assert_eq!(count_matches(&conn, "notes"), 200);
    let all_bytes = cache_stats(&fts_attachment(&conn, "notes"))
        .cached_bytes
        .unwrap();

    conn.execute("ALTER TABLE docs RENAME COLUMN body TO content")
        .unwrap();
    conn.execute("ALTER TABLE notes RENAME COLUMN body TO content")
        .unwrap();
    let docs = fts_attachment(&conn, "docs");
    let notes = fts_attachment(&conn, "notes");
    assert_eq!(cache_stats(&docs).cached_bytes, Some(all_bytes));
    assert_eq!(
        collected(
            &conn,
            "SELECT count(*) FROM docs WHERE fts_match(content, 'common')"
        ),
        vec![vec![Value::from_i64(200)]]
    );
    let stats = cache_stats(&docs);
    assert_eq!(stats.full_snapshot_loads, Some(0));
    assert_eq!(stats.cached_bytes, Some(all_bytes));

    assert_eq!(cache_stats(&notes).cached_connection_count, Some(0));
    conn.execute("DROP INDEX notes_fts").unwrap();
    assert_eq!(cache_stats(&docs).cached_bytes, Some(docs_bytes));
}

/// Lowering `PRAGMA fts_cache_size` removes cached searchers and segments at once, before any
/// query of the index, and 0 removes everything. Raising it loads nothing.
#[cfg(feature = "test_helper")]
#[test]
fn fts_cache_size_lowering_trims_now() {
    let tmp_db = crate::common::TempDatabase::builder()
        .with_opts(turso_core::DatabaseOpts::new().with_index_method(true))
        .build();
    let conn = tmp_db.connect_limbo();
    let other = tmp_db.connect_limbo();
    conn.execute("PRAGMA fts_merge_threshold = 0").unwrap();
    table_in_segments(&conn, "docs", 4);
    let docs = fts_attachment(&conn, "docs");
    assert_eq!(count_matches(&conn, "docs"), 400);
    let stats = cache_stats(&docs);
    let all_bytes = stats.cached_bytes.unwrap();
    assert_eq!(stats.cached_connection_count, Some(1));

    // The searcher needs every segment, which no longer fit; the segments that fit stay.
    let limit = all_bytes / 2;
    other
        .execute(format!("PRAGMA fts_cache_size = {limit}"))
        .unwrap();
    let stats = cache_stats(&docs);
    assert_eq!(stats.cached_connection_count, Some(0));
    assert!(stats.cached_bytes.unwrap() <= limit);
    assert!(stats.cached_bytes.unwrap() > 0);

    other.execute("PRAGMA fts_cache_size = 0").unwrap();
    let stats = cache_stats(&docs);
    assert_eq!(stats.cached_bytes, Some(0));
    assert_eq!(stats.cached_connection_count, Some(0));

    other.execute("PRAGMA fts_cache_size = 201326592").unwrap();
    assert_eq!(cache_stats(&docs).cached_bytes, Some(0));
    assert_eq!(count_matches(&conn, "docs"), 400);
    let stats = cache_stats(&docs);
    assert!(stats.cached_bytes.unwrap() > 0);
    assert_eq!(stats.cached_connection_count, Some(1));
}

/// The database empties its FTS cache when its last connection closes, or is dropped without
/// close(), and `PRAGMA fts_cache_size` keeps its value. The next query loads the index again.
/// The temporary database of a connection has no other connection, so it empties its cache when
/// that connection closes.
#[cfg(feature = "test_helper")]
#[test]
fn fts_last_connection_close_clears_caches() {
    let tmp_db = crate::common::TempDatabase::builder()
        .with_opts(turso_core::DatabaseOpts::new().with_index_method(true))
        .build();
    let first = tmp_db.connect_limbo();
    let second = tmp_db.connect_limbo();
    table_in_segments(&first, "docs", 2);
    first.execute("PRAGMA fts_cache_size = 100000000").unwrap();
    assert_eq!(count_matches(&first, "docs"), 200);
    let docs = fts_attachment(&first, "docs");
    let cached = cache_stats(&docs).cached_bytes.unwrap();
    assert!(cached > 0);
    first
        .execute("CREATE TEMP TABLE scratch(id INTEGER PRIMARY KEY, body TEXT)")
        .unwrap();
    first
        .execute("CREATE INDEX temp.scratch_fts ON scratch USING fts(body)")
        .unwrap();
    first
        .execute("INSERT INTO scratch VALUES (1, 'common word')")
        .unwrap();
    assert_eq!(count_matches(&first, "scratch"), 1);
    let scratch = temp_fts_attachment(&first, "scratch");
    assert!(cache_stats(&scratch).cached_bytes.unwrap() > 0);

    second.close().unwrap();
    assert_eq!(cache_stats(&docs).cached_bytes, Some(cached));
    assert!(cache_stats(&scratch).cached_bytes.unwrap() > 0);

    first.close().unwrap();
    let stats = cache_stats(&docs);
    assert_eq!(stats.cached_bytes, Some(0));
    assert_eq!(stats.cached_connection_count, Some(0));
    assert_eq!(cache_stats(&scratch).cached_bytes, Some(0));

    let third = tmp_db.connect_limbo();
    assert_eq!(
        collected(&third, "PRAGMA fts_cache_size"),
        vec![vec![Value::from_i64(100_000_000)]]
    );
    assert_eq!(count_matches(&third, "docs"), 200);
    assert!(cache_stats(&docs).cached_bytes.unwrap() > 0);

    drop(third);
    assert_eq!(cache_stats(&docs).cached_bytes, Some(0));
}

/// Creates `table` with an FTS index on `body`, and fills it with `segments` statements of 100
/// documents that each contain 'common'. Each statement writes one segment, unless a merge of
/// the write path combines them.
#[cfg(feature = "test_helper")]
fn table_in_segments(conn: &Arc<Connection>, table: &str, segments: i64) {
    conn.execute(format!(
        "CREATE TABLE {table}(id INTEGER PRIMARY KEY, body TEXT)"
    ))
    .unwrap();
    conn.execute(format!(
        "CREATE INDEX {table}_fts ON {table} USING fts(body)"
    ))
    .unwrap();
    for segment in 0..segments {
        let rows: Vec<String> = (0..100)
            .map(|offset| {
                let id = segment * 100 + offset;
                format!("({id}, 'common word{id} in {table} number {offset}')")
            })
            .collect();
        conn.execute(format!("INSERT INTO {table} VALUES {}", rows.join(", ")))
            .unwrap();
    }
}

#[cfg(feature = "test_helper")]
fn count_matches(conn: &Arc<Connection>, table: &str) -> i64 {
    let rows = collected(
        conn,
        &format!("SELECT count(*) FROM {table} WHERE fts_match(body, 'common')"),
    );
    rows[0][0].as_int().unwrap()
}

/// The FTS attachment of `{table}_fts` in the schema of `conn`.
#[cfg(feature = "test_helper")]
fn fts_attachment(
    conn: &Arc<Connection>,
    table: &str,
) -> Arc<dyn turso_core::index_method::IndexMethodAttachment> {
    conn.with_schema_mut(|schema| {
        schema
            .get_index(
                turso_core::NamespaceId::ROOT,
                table,
                &format!("{table}_fts"),
            )
            .and_then(|index| index.index_method.clone())
    })
    .unwrap()
    .expect("the FTS index must exist")
}

/// The FTS attachment of `{table}_fts` in the temporary database of `conn`.
#[cfg(feature = "test_helper")]
fn temp_fts_attachment(
    conn: &Arc<Connection>,
    table: &str,
) -> Arc<dyn turso_core::index_method::IndexMethodAttachment> {
    conn.with_schema(turso_core::TEMP_DB_ID, |schema| {
        schema
            .get_index(
                turso_core::NamespaceId::ROOT,
                table,
                &format!("{table}_fts"),
            )
            .and_then(|index| index.index_method.clone())
    })
    .expect("the FTS index must exist")
}

/// The statistics of a cursor that is not opened, so reading them loads nothing into the cache.
#[cfg(feature = "test_helper")]
fn cache_stats(
    attachment: &Arc<dyn turso_core::index_method::IndexMethodAttachment>,
) -> turso_core::index_method::IndexMethodTestStats {
    attachment.init().unwrap().test_stats().unwrap().unwrap()
}
