use super::*;
use crate::ast::{Expr, Literal, Name, Parameter, UnaryOperator};
use crate::{
    alloc::TursoVecInExt,
    index_method::{
        IndexMethod, IndexMethodAttachment, IndexMethodConfiguration, IndexMethodCostContext,
        IndexMethodCostEstimate, DEFAULT_FTS_CACHE_SIZE,
    },
    schema::IndexColumn,
};
use rustc_hash::FxHashMap;
use std::num::NonZeroU32;

#[test]
fn field_weights_accept_finite_positive_boundaries() {
    let columns = [
        IndexColumn::new("title", 0, crate::translate::collate::CollationSeq::BINARY),
        IndexColumn::new("body", 1, crate::translate::collate::CollationSeq::BINARY),
    ];
    for (input, expected) in [
        ("1e-45", f32::from_bits(1)),
        ("1.17549435e-38", f32::MIN_POSITIVE),
        ("0.5", 0.5),
        ("+1", 1.0),
        ("3.4028235e38", f32::MAX),
    ] {
        let weights = parse_field_weights(&format!("title={input},body=2"), &columns).unwrap();
        assert_eq!(weights["title"], expected, "{input}");
        assert_eq!(weights["body"], 2.0);
    }
}

#[test]
fn field_weights_rename_column() {
    let rename = |weights: &str, to: &str| -> Result<String> {
        let mut with_clause = vec![(
            Name::exact("WEIGHTS".to_string()),
            Box::new(Expr::Literal(Literal::String(weights.to_string()))),
        )];
        FtsIndexMethod.rename_column_in_with_clause(&mut with_clause, "title", to)?;
        let Expr::Literal(Literal::String(weights)) = *with_clause.remove(0).1 else {
            panic!("weights must stay a string literal");
        };
        Ok(weights)
    };
    assert_eq!(
        rename("'Title=2.0, body=1.5'", "Heading").unwrap(),
        "'Heading=2.0,body=1.5'"
    );
    assert_eq!(rename("'body = 1.5'", "heading").unwrap(), "'body = 1.5'");
    for to in ["a,b", "a=b", " a", "a ", "it's"] {
        assert!(rename("'title=2.0'", to).is_err(), "accepted {to:?}");
    }
}

fn test_attachment() -> FtsIndexAttachment {
    attachment_in_cache(&Arc::new(FtsCache::new(DEFAULT_FTS_CACHE_SIZE)), 1)
}

/// An attachment of the index whose incarnation is `index_incarnation`, in a
/// database whose FTS cache is `cache`. The cursors of these tests open no
/// database, so the attachment gets the cache and the incarnation that the
/// first open would give it.
fn attachment_in_cache(cache: &Arc<FtsCache>, index_incarnation: u64) -> FtsIndexAttachment {
    let attachment = FtsIndexAttachment::with_patterns(
        IndexMethodConfiguration {
            table_name: "docs".to_string(),
            index_name: "docs_fts".to_string(),
            columns: crate::alloc::vec![
                IndexColumn::new("title", 1, crate::translate::collate::CollationSeq::BINARY),
                IndexColumn::new("body", 2, crate::translate::collate::CollationSeq::BINARY)
            ],
            parameters: FxHashMap::<String, Value>::default(),
        },
        Vec::new(),
    )
    .unwrap();
    attachment.shared.bind_cache(cache);
    attachment.shared.set_index_incarnation(index_incarnation);
    attachment
}

/// Another attachment of the index of `attachment`, as a schema reparse makes
/// one: its cursors find the same cache and the same index incarnation.
fn reparsed_attachment(attachment: &FtsIndexAttachment) -> FtsIndexAttachment {
    let (cache, index_incarnation) = (
        attachment.shared.cache.get().unwrap(),
        attachment.shared.index_incarnation().unwrap(),
    );
    attachment_in_cache(cache, index_incarnation)
}

/// Assembles the searcher of a cursor of `attachment` over `segments`, which
/// enters the database's FTS cache.
fn assemble_searcher(attachment: &FtsIndexAttachment, segments: &[LoadedSegment]) -> FtsCursor {
    let mut cursor = FtsCursor::new(attachment);
    cursor.segments = segments.to_vec();
    cursor.snapshot_loaded = true;
    cursor.ensure_searcher().unwrap();
    cursor
}

#[test]
fn score_result_uses_the_fields_selected_by_the_query() {
    let attachment = test_attachment();
    // The score expression of the query patterns: fts_score(title, body, ?1).
    let args: Vec<Box<Expr>> = vec![
        Box::new(Expr::Id(Name::exact("title".to_string()))),
        Box::new(Expr::Id(Name::exact("body".to_string()))),
        Box::new(Expr::Parameter(Parameter::indexed(NonZeroU32::MIN))),
    ];
    let score = Expr::FunctionCall {
        name: Name::exact("fts_score".to_string()),
        distinctness: None,
        args: args.clone(),
        order_by: vec![],
        within_group: vec![],
        filter_over: ast::FunctionTail {
            filter_clause: None,
            over_clause: None,
        },
        schema_expr: Default::default(),
    };

    for (fields, expected_columns) in [("1", &[1][..]), ("0", &[0][..]), ("0,1", &[0, 1][..])] {
        let parameters = FxHashMap::from_iter([
            (1, Expr::Literal(Literal::String("'needle'".to_string()))),
            (
                crate::util::FTS_FIELD_PARAMETER,
                Expr::Literal(Literal::String(format!("'{fields}'"))),
            ),
        ]);
        let result = attachment.result_column(&score, &parameters).unwrap();
        let Expr::FunctionCall {
            args: result_args, ..
        } = result.as_ref()
        else {
            panic!("expected a score function");
        };
        assert_eq!(result_args.len(), expected_columns.len() + 1);
        for (&expected, actual) in expected_columns.iter().zip(result_args) {
            assert_eq!(actual.as_ref(), args[expected].as_ref());
        }
        assert_eq!(result_args.last().unwrap().as_ref(), &parameters[&1]);
    }
}

#[test]
fn indexed_text_is_not_duplicated_in_tantivy_document_store() {
    let attachment = test_attachment();
    for (_, field) in attachment.indexed_fields {
        assert!(
            !attachment.schema.get_field_entry(field).is_stored(),
            "FTS projections come from the base table, so storing indexed text duplicates data"
        );
    }
}

fn estimate_cost(pattern_idx: i64, limit: Option<Expr>) -> IndexMethodCostEstimate {
    let attachment = FtsIndexAttachment::with_patterns(
        IndexMethodConfiguration {
            table_name: "docs".to_string(),
            index_name: "docs_fts".to_string(),
            columns: crate::alloc::vec![IndexColumn::new(
                "body",
                1,
                crate::translate::collate::CollationSeq::BINARY
            )],
            parameters: FxHashMap::<String, Value>::default(),
        },
        Vec::new(),
    )
    .unwrap();
    let cursor = attachment.init().unwrap();
    let mut arguments = vec![Expr::Literal(Literal::String("'database'".to_string()))];
    arguments.extend(limit);

    cursor
        .estimate_cost(&IndexMethodCostContext {
            pattern_idx: pattern_idx as usize,
            base_table_rows: 100_000.0,
            arguments: &arguments,
        })
        .unwrap()
}

#[test]
fn fts_cost_estimate_applies_literal_limit_to_output_rows() {
    let unlimited = estimate_cost(FTS_PATTERN_MATCH, None);
    assert_eq!(unlimited.estimated_rows, 1_000);

    let limited = estimate_cost(
        FTS_PATTERN_MATCH_LIMIT,
        Some(Expr::Literal(Literal::Numeric("10".to_string()))),
    );
    assert_eq!(limited.estimated_rows, 10);
    assert!(limited.estimated_cost < unlimited.estimated_cost);
    let ranked = estimate_cost(
        FTS_PATTERN_SCORE,
        Some(Expr::Literal(Literal::Numeric("10".to_string()))),
    );
    assert_eq!(ranked.estimated_rows, 10);
    assert!(
        ranked.estimated_cost > limited.estimated_cost,
        "global score ordering must account for scoring all matches"
    );

    let zero = estimate_cost(
        FTS_PATTERN_MATCH_LIMIT,
        Some(Expr::Literal(Literal::Numeric("0".to_string()))),
    );
    assert_eq!(zero.estimated_rows, 0);

    let negative = estimate_cost(
        FTS_PATTERN_MATCH_LIMIT,
        Some(Expr::Unary(
            UnaryOperator::Negative,
            Box::new(Expr::Literal(Literal::Numeric("1".to_string()))),
        )),
    );
    assert_eq!(negative.estimated_rows, unlimited.estimated_rows);

    let dynamic = estimate_cost(
        FTS_PATTERN_MATCH_LIMIT,
        Some(Expr::Parameter(Parameter::indexed(NonZeroU32::MIN))),
    );
    assert_eq!(dynamic.estimated_rows, unlimited.estimated_rows);
}

#[test]
fn chunk_assembly_rejects_stray_chunk_numbers_without_panicking() {
    let path = std::path::Path::new("x.term");
    let mut chunks: HashMap<i64, Vec<u8>> = HashMap::default();
    chunks.insert(0, vec![1, 2, 3]);
    chunks.insert(1, vec![4, 5]);
    assert_eq!(
        assemble_chunks(path, chunks.clone(), &DynAllocator::default())
            .unwrap()
            .as_slice(),
        &[1, 2, 3, 4, 5]
    );

    // A negative chunk number next to valid ones: it is counted but never
    // written, so assembly must error rather than hand out uninitialized
    // bytes or trip an assert.
    chunks.insert(-1, vec![9]);
    assert!(matches!(
        assemble_chunks(path, chunks.clone(), &DynAllocator::default()),
        Err(LimboError::Corrupt(_))
    ));

    // A hole is reported as the missing chunk.
    chunks.remove(&-1);
    chunks.remove(&0);
    assert!(matches!(
        assemble_chunks(path, chunks, &DynAllocator::default()),
        Err(LimboError::Corrupt(_))
    ));
}

#[test]
fn snapshot_directory_reads_shared_file_bytes_without_copying() {
    use tantivy::directory::Directory;

    let path = std::path::Path::new("segment.term");
    let mut bytes =
        <DynVec<u8> as TursoVecInExt<u8, DynAllocator>>::new_in(DynAllocator::default());
    bytes.try_extend([3, 5, 7, 11, 13]).unwrap();
    let data = Arc::new(bytes);
    let files = HashMap::from_iter([(path.to_path_buf(), Arc::clone(&data))]);
    let mut meta_json =
        <DynVec<u8> as TursoVecInExt<u8, DynAllocator>>::new_in(DynAllocator::default());
    meta_json.try_extend(b"metadata".iter().copied()).unwrap();
    let directory = SnapshotDirectory::new(files, meta_json);
    assert!(directory.exists(path).unwrap());
    assert!(directory.exists(std::path::Path::new("meta.json")).unwrap());
    assert!(!directory
        .exists(std::path::Path::new("missing.term"))
        .unwrap());
    assert_eq!(directory.atomic_read(path).unwrap(), &[3, 5, 7, 11, 13]);
    assert_eq!(
        directory
            .atomic_read(std::path::Path::new("meta.json"))
            .unwrap(),
        b"metadata"
    );
    let handle = directory.get_file_handle(path).unwrap();
    let read = handle.read_bytes(1..4).unwrap();

    assert_eq!(read.as_slice(), &[5, 7, 11]);
    assert_eq!(read.as_slice().as_ptr(), data[1..].as_ptr());
    let meta = directory
        .get_file_handle(std::path::Path::new("meta.json"))
        .unwrap()
        .read_bytes(1..5)
        .unwrap();
    assert_eq!(meta.as_slice(), b"etad");
    let other_meta = directory
        .get_file_handle(std::path::Path::new("meta.json"))
        .unwrap()
        .read_bytes(1..5)
        .unwrap();
    assert_eq!(meta.as_slice().as_ptr(), other_meta.as_slice().as_ptr());
}

#[test]
fn query_limit_is_exact_and_bounded_by_live_documents() {
    assert_eq!(bounded_query_limit(None, 1_500_000), 1_500_000);
    assert_eq!(bounded_query_limit(Some(-1), 1_500_000), 1_500_000);
    assert_eq!(bounded_query_limit(Some(i64::MAX), 37), 37);
    assert_eq!(bounded_query_limit(Some(12), 37), 12);
    assert_eq!(bounded_query_limit(Some(0), 37), 0);
    assert_eq!(bounded_query_limit(None, 0), 0);
}

/// Build one segment through the private write path and reopen it through a
/// synthesized snapshot view — the round trip every write and read takes,
/// without a database underneath.
fn build_and_load_segment(
    attachment: &FtsIndexAttachment,
    docs: &[(i64, &str)],
) -> (LoadedSegment, Vec<PendingRow>) {
    let mut cursor_docs = Vec::new();
    for (rowid, text) in docs {
        let mut doc = TantivyDocument::default();
        doc.add_i64(attachment.rowid_field, *rowid);
        doc.add_text(attachment.indexed_fields[0].1, *text);
        cursor_docs.push(BufferedDoc { rowid: *rowid, doc });
    }
    let mut cursor = FtsCursor::new(attachment);
    cursor.doc_buffer = cursor_docs;
    let (segment, rows) = cursor.build_segment().unwrap();
    (segment.expect("non-empty buffer builds a segment"), rows)
}

#[test]
fn segment_build_round_trips_through_synthesized_snapshot() {
    let attachment = test_attachment();
    let (segment, rows) = build_and_load_segment(
        &attachment,
        &[(1, "hello turso"), (2, "hello world"), (3, "goodbye")],
    );
    assert_eq!(segment.descriptor.max_doc, 3);
    // Rows: chunks for every captured file plus one descriptor row.
    let descriptor_rows = rows
        .iter()
        .filter(|row| row.path.starts_with(FTS2_SEGMENT_PREFIX))
        .count();
    assert_eq!(descriptor_rows, 1);
    assert!(rows
        .iter()
        .all(|row| row.path.starts_with(FTS2_PATH_PREFIX)));

    // Reopen through a snapshot view and query it.
    let mut cursor = FtsCursor::new(&attachment);
    cursor.segments = vec![segment];
    cursor.snapshot_loaded = true;
    cursor.ensure_searcher().unwrap();
    let searcher = cursor.searcher.as_ref().unwrap();
    assert_eq!(searcher.num_docs(), 3);

    let parser = cursor.cached_parser.as_ref().unwrap();
    let (query, errors) = parser.parse_query_lenient("hello");
    assert!(errors.is_empty());
    let hits = searcher.search(&query, &tantivy::collector::Count).unwrap();
    assert_eq!(hits, 2);
}

#[test]
fn merged_segment_files_can_be_rekeyed_to_a_minted_id() {
    let attachment = test_attachment();
    let (segment, _) = build_and_load_segment(
        &attachment,
        &[(1, "hello turso"), (2, "hello world"), (3, "goodbye")],
    );
    let minted = SegmentId::from_uuid_string("0123456789abcdef0123456789abcdef").unwrap();
    assert_ne!(segment.id(), minted);

    let files: HashMap<PathBuf, FileBytes> = segment
        .data
        .files
        .iter()
        .map(|(name, bytes)| (PathBuf::from(name), Arc::clone(bytes)))
        .collect();
    let renamed = rename_segment_files(files.clone(), &segment.id(), &minted).unwrap();
    assert_eq!(renamed.len(), files.len());
    assert!(renamed
        .keys()
        .all(|path| path.to_str().unwrap().starts_with(&minted.uuid_string())));

    // The renamed files open and answer queries under the new id: the
    // bytes never embed the segment id.
    let (rekeyed, _) = segment_rows_from_files(
        minted,
        segment.descriptor.max_doc,
        renamed,
        segment.data.identities.clone(),
    )
    .unwrap();
    let rekeyed = rekeyed.expect("non-empty segment");
    assert_eq!(rekeyed.id(), minted);
    let mut cursor = FtsCursor::new(&attachment);
    cursor.segments = vec![rekeyed];
    cursor.snapshot_loaded = true;
    cursor.ensure_searcher().unwrap();
    let searcher = cursor.searcher.as_ref().unwrap();
    let (query, _) = cursor
        .cached_parser
        .as_ref()
        .unwrap()
        .parse_query_lenient("hello");
    assert_eq!(
        searcher.search(&query, &tantivy::collector::Count).unwrap(),
        2
    );

    // A file that is not named after the source segment is a bug, not
    // something to rename silently.
    let mut stray = files;
    stray.insert(
        PathBuf::from("meta.json"),
        Arc::new(<DynVec<u8> as TursoVecInExt<u8, DynAllocator>>::new_in(
            DynAllocator::default(),
        )),
    );
    assert!(matches!(
        rename_segment_files(stray, &segment.id(), &minted),
        Err(LimboError::InternalError(_))
    ));
}

#[test]
fn tombstoned_docs_are_invisible_at_the_reader_level() {
    let attachment = test_attachment();
    let (mut segment, _) = build_and_load_segment(
        &attachment,
        &[(1, "hello turso"), (2, "hello world"), (3, "goodbye")],
    );

    let mut cursor = FtsCursor::new(&attachment);
    cursor.segments = vec![segment.clone()];
    cursor.snapshot_loaded = true;
    let postings = cursor.live_postings_for_rowid(2).unwrap();
    assert_eq!(postings.len(), 1);
    let (segment_id, doc_id) = postings[0];
    assert_eq!(segment_id, segment.id());

    // Tombstone rowid 2 and rebuild the view: the posting must disappear
    // from every query path, including counts.
    segment.deleted.insert(doc_id);
    let mut cursor = FtsCursor::new(&attachment);
    cursor.segments = vec![segment];
    cursor.snapshot_loaded = true;
    cursor.ensure_searcher().unwrap();
    let searcher = cursor.searcher.as_ref().unwrap();
    assert_eq!(searcher.num_docs(), 2);
    let parser = cursor.cached_parser.as_ref().unwrap();
    let (query, _) = parser.parse_query_lenient("hello");
    let hits = searcher.search(&query, &tantivy::collector::Count).unwrap();
    assert_eq!(hits, 1, "the tombstoned posting must not match");
    assert!(cursor.live_postings_for_rowid(2).unwrap().is_empty());
}

#[test]
fn rowid_lookup_uses_current_deletes_with_reordered_segments() {
    let attachment = test_attachment();
    let (first, _) = build_and_load_segment(&attachment, &[(7, "first"), (9, "other")]);
    let (second, _) = build_and_load_segment(&attachment, &[(11, "other"), (7, "second")]);
    let first_id = first.id();
    let second_id = second.id();
    let mut cursor = FtsCursor::new(&attachment);
    cursor.segments = vec![first, second];
    cursor.snapshot_loaded = true;
    cursor.ensure_searcher().unwrap();
    cursor.segments.reverse();
    let hits: HashSet<_> = cursor
        .live_postings_for_rowid(7)
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(hits, HashSet::from_iter([(first_id, 0), (second_id, 1)]));
    cursor.segments[0].deleted.insert(1);
    assert_eq!(
        cursor.live_postings_for_rowid(7).unwrap(),
        vec![(first_id, 0)]
    );
    assert!(cursor.live_postings_for_rowid(99).unwrap().is_empty());
}

fn identities_of(segment: &LoadedSegment) -> Vec<DocumentIdentity> {
    (0..segment.descriptor.max_doc)
        .map(|position| segment.data.identities.identity_of(position).unwrap())
        .collect()
}

#[test]
fn segment_load_reads_the_identities_the_build_wrote() {
    let attachment = test_attachment();
    let (segment, _) = build_and_load_segment(
        &attachment,
        &[(1, "hello turso"), (2, "hello world"), (3, "goodbye")],
    );
    let written = identities_of(&segment);
    assert_eq!(written.len(), 3);
    assert!(written
        .iter()
        .all(|identity| identity.raw() > u128::from(u64::MAX)));
    assert!(
        written.windows(2).all(|pair| pair[0] != pair[1]),
        "every document gets its own identity"
    );

    // A segment loaded from storage reads its identities from the fast
    // field. A merged segment and every cache miss do the same.
    let files: HashMap<PathBuf, FileBytes> = segment
        .data
        .files
        .iter()
        .map(|(name, bytes)| (PathBuf::from(name), Arc::clone(bytes)))
        .collect();
    let scratch = attachment.shared.scratch_index(&attachment.schema).unwrap();
    let read_back = read_segment_identities(
        &scratch,
        &attachment.schema,
        segment.id(),
        segment.descriptor.max_doc,
        files,
        &DynAllocator::default(),
    )
    .unwrap();
    assert_eq!(read_back, segment.data.identities);

    let mut cursor = FtsCursor::new(&attachment);
    cursor.segments = vec![segment];
    cursor.ensure_searcher().unwrap();
    let reader = &cursor.searcher.as_ref().unwrap().segment_readers()[0];
    let hi = reader.fast_fields().u64(IDENTITY_HI_FIELD).unwrap();
    let lo = reader.fast_fields().u64(IDENTITY_LO_FIELD).unwrap();
    for (position, identity) in written.iter().enumerate() {
        assert_eq!(
            hi.first(position as u32),
            Some((identity.raw() >> 64) as u64)
        );
        assert_eq!(lo.first(position as u32), Some(identity.raw() as u64));
    }

    let (other, _) = build_and_load_segment(&attachment, &[(4, "other")]);
    assert!(
        !written.contains(&other.data.identities.identity_of(0).unwrap()),
        "identities of different builds must not collide"
    );
}

#[test]
fn segment_load_rejects_the_old_identity_field() {
    let attachment = test_attachment();
    let mut schema = Schema::builder();
    let rowid = schema.add_i64_field(
        ROWID_FIELD,
        tantivy::schema::INDEXED | tantivy::schema::FAST,
    );
    let identity = schema.add_u64_field("doc_identity", tantivy::schema::FAST);
    let directory = BuildDirectory::default();
    let index = Index::create(directory.clone(), schema.build(), IndexSettings::default()).unwrap();
    let id = SegmentId::generate_random();
    let mut writer = SegmentWriter::for_segment(
        DEFAULT_MEMORY_BUDGET_BYTES,
        index.segment(index.new_segment_meta(id, 0)),
    )
    .unwrap();
    let mut document = TantivyDocument::default();
    document.add_i64(rowid, 7);
    document.add_u64(identity, 902);
    writer
        .add_document(AddOperation {
            opstamp: 0,
            document,
        })
        .unwrap();
    writer.finalize().unwrap();

    let scratch = attachment.shared.scratch_index(&attachment.schema).unwrap();
    let error = read_segment_identities(
        &scratch,
        &attachment.schema,
        id,
        1,
        directory.captured_files(),
        &DynAllocator::default(),
    )
    .unwrap_err();
    assert!(matches!(&error, LimboError::Corrupt(_)));
    assert!(error.to_string().contains("rebuild the index"), "{error}");
}

#[test]
fn segment_files_do_not_depend_on_the_writer_memory_budget() {
    // `build_segment` gives the segment writer of a small batch a small
    // memory budget. Tantivy uses the budget only for the initial size of its
    // term table, and FTS stores the segment files in the database. Thus the
    // files must be the same for each budget, also when the table grows.
    let attachment = test_attachment();
    let cursor = FtsCursor::new(&attachment);
    let segment_id = SegmentId::generate_random();
    let build = |memory_budget: usize| {
        let directory = BuildDirectory::default();
        let index = Index::create(
            directory.clone(),
            attachment.schema.clone(),
            IndexSettings::default(),
        )
        .unwrap();
        cursor.register_tokenizers(&index);
        let mut writer = SegmentWriter::for_segment(
            memory_budget,
            index.segment(index.new_segment_meta(segment_id, 0)),
        )
        .unwrap();
        // About 3,000 different terms: the smallest table (2^10 entries)
        // grows three times.
        for rowid in 0..1000i64 {
            let mut document = TantivyDocument::default();
            document.add_i64(attachment.rowid_field, rowid);
            document.add_text(attachment.indexed_fields[0].1, format!("title {rowid}"));
            document.add_text(
                attachment.indexed_fields[1].1,
                format!("body word{rowid} shared text{}", rowid % 7),
            );
            document.add_u64(attachment.identity_hi_field, 1);
            document.add_u64(attachment.identity_lo_field, rowid as u64);
            writer
                .add_document(AddOperation {
                    opstamp: 0,
                    document,
                })
                .unwrap();
        }
        writer.finalize().unwrap();
        let mut files: Vec<_> = directory
            .captured_files()
            .into_iter()
            .map(|(path, bytes)| (path, bytes.to_vec()))
            .collect();
        files.sort();
        files
    };
    let smallest = build(FtsCursor::segment_memory_budget(1));
    let largest = build(DEFAULT_MEMORY_BUDGET_BYTES);
    assert!(!largest.is_empty());
    assert_eq!(smallest, largest);
}

#[test]
fn merge_keeps_document_identities_and_retires_only_dropped_tombstones() {
    let attachment = test_attachment();
    let (mut first, _) = build_and_load_segment(&attachment, &[(1, "alpha one"), (2, "alpha two")]);
    let (mut second, _) =
        build_and_load_segment(&attachment, &[(3, "alpha three"), (4, "alpha four")]);
    let first_ids = identities_of(&first);
    let second_ids = identities_of(&second);

    // Delete rowids 2 and 3: one document in each input segment.
    first.deleted.insert(1);
    second.deleted.insert(0);
    let dropped = [first_ids[1], second_ids[0]];
    let kept = [first_ids[0], second_ids[1]];

    let mut cursor = FtsCursor::new(&attachment);
    cursor.segments = vec![first.clone(), second.clone()];
    cursor.snapshot_loaded = true;
    let candidates: HashSet<SegmentId> = [first.id(), second.id()].into_iter().collect();
    cursor.stage_merge_of_segments(&candidates).unwrap();
    let publish = cursor.publish.take().expect("merge staged a publication");

    let PublishApply::ReplaceSegments(merged) = publish.apply else {
        panic!("a merge replaces the visible segment set");
    };
    assert_eq!(merged.len(), 1);
    let merged = merged.into_iter().next().unwrap();
    assert_eq!(merged.descriptor.max_doc, 2);
    assert_eq!(
        identities_of(&merged).into_iter().collect::<BTreeSet<_>>(),
        kept.into_iter().collect::<BTreeSet<_>>(),
        "surviving documents keep the identity they were indexed with"
    );

    // The rowid of each survivor still maps to its original identity.
    cursor.segments = vec![merged.clone()];
    cursor.invalidate_snapshot_view();
    for (rowid, identity) in [(1, kept[0]), (4, kept[1])] {
        let postings = cursor.live_postings_for_rowid(rowid).unwrap();
        assert_eq!(postings.len(), 1);
        assert_eq!(
            merged.data.identities.identity_of(postings[0].1),
            Some(identity)
        );
    }
    // A tombstone written against an input segment still hides the
    // document in the merged one.
    assert_eq!(
        merged
            .data
            .identities
            .tombstoned_positions(&HashSet::from_iter([kept[1]]))
            .len(),
        1
    );

    // The merge deletes only the tombstone rows of the dropped documents.
    // It also deletes the chunk rows of both inputs. The registry rows are
    // not its job: the claim that runs before it deleted them already.
    let targets = publish
        .deleter
        .expect("merge retires rows")
        .targets()
        .to_vec();
    let tombstone_targets: Vec<&PathTarget> = targets
        .iter()
        .filter(|target| matches!(target, PathTarget::Exact(path) if path.starts_with(FTS2_TOMB_PREFIX)))
        .collect();
    assert_eq!(
        tombstone_targets,
        dropped
            .iter()
            .map(|identity| PathTarget::Exact(document_tombstone_path(*identity)))
            .collect::<Vec<_>>()
            .iter()
            .collect::<Vec<_>>()
    );
    for input in [&first, &second] {
        assert!(!targets.contains(&PathTarget::Exact(segment_registry_path(&input.id()))));
        assert!(targets.contains(&PathTarget::Prefix(segment_chunk_prefix(&input.id()))));
    }
}

#[test]
fn snapshots_with_different_segment_sets_do_not_share_searchers() {
    let attachment = test_attachment();
    let (segment_a, _) = build_and_load_segment(&attachment, &[(1, "alpha")]);
    let (segment_b, _) = build_and_load_segment(&attachment, &[(2, "beta")]);

    let key_a = searcher_key(std::slice::from_ref(&segment_a));
    let key_ab = searcher_key(&[segment_a.clone(), segment_b]);
    assert_ne!(key_a, key_ab);

    // Tombstone state is part of the identity.
    let mut tombstoned = segment_a.clone();
    tombstoned.deleted.insert(0);
    assert_ne!(
        searcher_key(std::slice::from_ref(&segment_a)),
        searcher_key(std::slice::from_ref(&tombstoned))
    );
}

#[test]
fn fts_cache_keeps_segments_within_the_limit() {
    let cache = FtsCache::new(250);
    let make_data = |bytes: usize| {
        let mut files = HashMap::default();
        let mut data = DynVec::try_with_capacity_in(bytes, DynAllocator::default()).unwrap();
        data.try_extend(std::iter::repeat_n(0u8, bytes)).unwrap();
        files.insert("f".to_string(), Arc::new(data));
        Arc::new(SegmentData::new(files, SegmentIdentities::new(Vec::new())))
    };
    let index = 1;
    let a = SegmentId::generate_random();
    let b = SegmentId::generate_random();
    let c = SegmentId::generate_random();
    assert!(cache.insert_segment(index, a, &make_data(100)));
    assert!(cache.insert_segment(index, b, &make_data(100)));
    assert!(cache.insert_segment(index, c, &make_data(100)));
    assert!(cache.segment(&a).is_none(), "oldest entry evicted");
    assert!(cache.segment(&b).is_some());
    assert!(cache.segment(&c).is_some());
    assert_eq!(cache.retained_bytes(), 200);

    // An entry larger than the limit is not cached, and the others stay.
    assert!(!cache.insert_segment(index, a, &make_data(1000)));
    assert!(cache.segment(&a).is_none());
    assert!(cache.segment(&b).is_some());
    assert!(cache.segment(&c).is_some());

    // Lowering the limit removes the least recently used entries at once.
    assert!(cache.segment(&b).is_some());
    cache.set_limit(150);
    assert!(cache.segment(&c).is_none());
    assert!(cache.segment(&b).is_some());
    assert_eq!(cache.retained_bytes(), 100);

    cache.set_limit(0);
    assert!(cache.segment(&b).is_none());
    assert_eq!(cache.retained_bytes(), 0);
    assert!(!cache.insert_segment(index, b, &make_data(100)));
    assert_eq!(cache.limit(), 0);
}

#[test]
fn fts_cache_keeps_searchers_together_with_their_segments() {
    let attachment = test_attachment();
    let cache = Arc::clone(attachment.shared.cache.get().unwrap());
    let attachment_id = attachment.shared.id;
    let (first, _) = build_and_load_segment(&attachment, &[(1, "alpha")]);
    let (second, _) = build_and_load_segment(&attachment, &[(2, "bravo")]);
    let both = first.data.total_bytes + second.data.total_bytes;
    let mut cursor = FtsCursor::new(&attachment);
    cursor.snapshot_loaded = true;
    let mut assemble = |segments: Vec<LoadedSegment>| {
        cursor.segments = segments;
        cursor.invalidate_snapshot_view();
        cursor.ensure_searcher().unwrap();
        searcher_key(&cursor.segments)
    };
    let pair = assemble(vec![first.clone(), second.clone()]);
    let single = assemble(vec![first.clone()]);

    // A cached searcher keeps its segments cached. Both searchers read the
    // first segment, whose bytes count once.
    assert_eq!(cache.searcher_count(attachment_id), 2);
    assert_eq!(cache.retained_bytes(), both);

    // A limit below both segments removes the least recently used searcher
    // first, then the segment that no cached searcher reads any more.
    cache.set_limit(both - 1);
    assert!(cache.searcher(attachment_id, &pair).is_none());
    assert!(cache.searcher(attachment_id, &single).is_some());
    assert_eq!(cache.retained_bytes(), first.data.total_bytes);

    // A searcher whose segments do not fit in the limit is not cached.
    let rejections = || {
        attachment
            .shared
            .stats
            .cache_admission_rejections
            .load(Ordering::Relaxed)
    };
    let rejected_before = rejections();
    let pair = assemble(vec![first, second]);
    assert_eq!(rejections(), rejected_before + 1);
    assert!(cache.searcher(attachment_id, &pair).is_none());
    assert!(cache.retained_bytes() < both);
}

#[test]
fn zero_cache_limit_removes_searchers_and_segment_bytes() {
    let attachment = test_attachment();
    let cache = Arc::clone(attachment.shared.cache.get().unwrap());
    let attachment_id = attachment.shared.id;
    let (segment, _) = build_and_load_segment(&attachment, &[(7, "alpha"), (11, "bravo")]);
    let mut cursor = FtsCursor::new(&attachment);
    cursor.segments = vec![segment.clone()];
    cursor.snapshot_loaded = true;
    cursor.ensure_searcher().unwrap();
    let key = searcher_key(&cursor.segments);
    assert!(cache.searcher(attachment_id, &key).is_some());
    assert!(cache.segment(&segment.id()).is_some());

    cache.set_limit(0);
    assert!(cache.searcher(attachment_id, &key).is_none());
    assert!(cache.segment(&segment.id()).is_none());
    assert_eq!(cache.retained_bytes(), 0);
    cursor.invalidate_snapshot_view();
    cursor.ensure_searcher().unwrap();
    assert!(cache.searcher(attachment_id, &key).is_none());
    assert_eq!(cursor.searcher.as_ref().unwrap().num_docs(), 2);
}

/// A limit of 0 keeps nothing, not even the searcher of an empty index, whose
/// segments have no bytes.
#[test]
fn zero_cache_limit_keeps_no_searcher_of_an_empty_index() {
    let attachment = test_attachment();
    let cache = Arc::clone(attachment.shared.cache.get().unwrap());
    let attachment_id = attachment.shared.id;
    let mut cursor = assemble_searcher(&attachment, &[]);
    assert_eq!(cache.searcher_count(attachment_id), 1);

    cache.set_limit(0);
    assert_eq!(cache.searcher_count(attachment_id), 0);
    let rejections = || {
        attachment
            .shared
            .stats
            .cache_admission_rejections
            .load(Ordering::Relaxed)
    };
    let rejected_before = rejections();
    cursor.invalidate_snapshot_view();
    cursor.ensure_searcher().unwrap();
    assert_eq!(cache.searcher_count(attachment_id), 0);
    assert_eq!(rejections(), rejected_before + 1);
    assert_eq!(cursor.searcher.as_ref().unwrap().num_docs(), 0);
}

/// The searchers of an attachment go with the attachment, since the
/// attachment that replaces it (after a schema reparse or RENAME COLUMN)
/// cannot use them. The segments stay for that attachment.
#[test]
fn fts_cache_removes_the_searchers_of_a_dropped_attachment() {
    let old = test_attachment();
    let cache = Arc::clone(old.shared.cache.get().unwrap());
    let (segment, _) = build_and_load_segment(&old, &[(1, "alpha"), (2, "bravo")]);
    let segments = [segment];
    assemble_searcher(&old, &segments);
    let bytes = cache.retained_bytes();
    let new = reparsed_attachment(&old);
    assemble_searcher(&new, &segments);
    let (old_id, new_id) = (old.shared.id, new.shared.id);
    assert_eq!(cache.searcher_count(old_id), 1);
    assert_eq!(cache.searcher_count(new_id), 1);
    assert_eq!(cache.retained_bytes(), bytes);

    drop(old);
    assert_eq!(cache.searcher_count(old_id), 0);
    assert_eq!(cache.searcher_count(new_id), 1);
    assert_eq!(cache.retained_bytes(), bytes);
}

/// A segment counts for its index, whichever attachment of the index read it
/// last, so the cost estimate of every attachment counts the cached bytes of
/// the index. Removing the index removes its segments and the searchers of
/// all its attachments, and keeps the entries of the other indexes.
#[test]
fn fts_cache_counts_segments_for_their_index() {
    let docs = test_attachment();
    let cache = Arc::clone(docs.shared.cache.get().unwrap());
    let docs_again = reparsed_attachment(&docs);
    let notes = attachment_in_cache(&cache, 2);
    let (first, _) = build_and_load_segment(&docs, &[(1, "alpha")]);
    let (second, _) = build_and_load_segment(&docs, &[(2, "bravo")]);
    let (note, _) = build_and_load_segment(&notes, &[(3, "charlie")]);
    let docs_bytes = first.data.total_bytes + second.data.total_bytes;
    assemble_searcher(&docs, &[first.clone(), second]);
    assemble_searcher(&docs_again, &[first]);
    assemble_searcher(&notes, std::slice::from_ref(&note));
    let index_bytes = |attachment: &FtsIndexAttachment| {
        let (cache, index_incarnation) = attachment.shared.index_cache().unwrap();
        cache.index_bytes(index_incarnation)
    };
    assert_eq!(index_bytes(&docs), docs_bytes);
    assert_eq!(index_bytes(&docs_again), docs_bytes);
    assert_eq!(index_bytes(&notes), note.data.total_bytes);

    cache.remove_index(docs.shared.index_incarnation().unwrap());
    assert_eq!(cache.searcher_count(docs.shared.id), 0);
    assert_eq!(cache.searcher_count(docs_again.shared.id), 0);
    assert_eq!(cache.searcher_count(notes.shared.id), 1);
    assert_eq!(index_bytes(&docs), 0);
    assert_eq!(cache.retained_bytes(), note.data.total_bytes);
}

/// Two cursors that load the same segment cold each hold their own copy of
/// its bytes, and the cache counts one copy. A searcher over the copy that is
/// not cached replaces it while no cached searcher reads the cached one, and
/// is not kept once one does.
#[test]
fn fts_cache_counts_one_copy_of_a_segment_that_two_cold_loads_read() {
    let attachment = test_attachment();
    let cache = Arc::clone(attachment.shared.cache.get().unwrap());
    let (index_incarnation, attachment_id) = (
        attachment.shared.index_incarnation().unwrap(),
        attachment.shared.id,
    );
    let (first_load, _) = build_and_load_segment(&attachment, &[(1, "alpha"), (2, "bravo")]);
    // Another cold load of the same segment: equal bytes, another allocation.
    let mut second_load = first_load.clone();
    second_load.data = Arc::new(SegmentData::new(
        first_load.data.files.clone(),
        first_load.data.identities.clone(),
    ));
    let id = first_load.id();
    // Both loaders cache the segment, and the cache keeps the first copy.
    assert!(cache.insert_segment(index_incarnation, id, &first_load.data));
    assert!(cache.insert_segment(index_incarnation, id, &second_load.data));
    assert!(Arc::ptr_eq(&cache.segment(&id).unwrap(), &first_load.data));
    let rejections = || {
        attachment
            .shared
            .stats
            .cache_admission_rejections
            .load(Ordering::Relaxed)
    };
    let rejected_before = rejections();

    // The second loader caches its searcher first. Its copy replaces the
    // first one, which no cached searcher reads, and counts once.
    let _second = assemble_searcher(&attachment, std::slice::from_ref(&second_load));
    assert_eq!(cache.searcher_count(attachment_id), 1);
    assert_eq!(cache.retained_bytes(), second_load.data.total_bytes);
    assert!(Arc::ptr_eq(&cache.segment(&id).unwrap(), &second_load.data));

    // The first loader's snapshot has one more delete, so its searcher is
    // another entry, over the first copy. The cache cannot count that copy
    // while a cached searcher reads the second one, so it does not keep the
    // searcher, and the cursor still answers.
    let mut tombstoned = first_load;
    tombstoned.deleted.insert(0);
    let first = assemble_searcher(&attachment, &[tombstoned]);
    assert_eq!(rejections(), rejected_before + 1);
    assert_eq!(cache.searcher_count(attachment_id), 1);
    assert_eq!(cache.retained_bytes(), second_load.data.total_bytes);
    assert!(Arc::ptr_eq(&cache.segment(&id).unwrap(), &second_load.data));
    assert_eq!(first.searcher.as_ref().unwrap().num_docs(), 1);
}

#[test]
fn segment_byte_cache_counts_spare_file_capacity() {
    let mut bytes = DynVec::try_with_capacity_in(128, DynAllocator::default()).unwrap();
    bytes.try_extend([1, 2]).unwrap();
    let files = HashMap::from_iter([("f".to_string(), Arc::new(bytes))]);
    let segment = SegmentData::new(files, SegmentIdentities::new(Vec::new()));

    assert_eq!(segment.files["f"].len(), 2);
    assert_eq!(segment.total_bytes, 128);
}

#[test]
fn query_rowid_readers_follow_cached_searcher_order_and_snapshot() {
    let attachment = test_attachment();
    let (first, _) = build_and_load_segment(
        &attachment,
        &[(91, "alpha alpha"), (-7, "alpha beta gamma")],
    );
    let (second, _) =
        build_and_load_segment(&attachment, &[(400, "beta alpha"), (13, "beta delta")]);
    let mut original = FtsCursor::new(&attachment);
    original.segments = vec![first.clone(), second.clone()];
    original.ensure_searcher().unwrap();

    let mut cached = FtsCursor::new(&attachment);
    cached.segments = vec![second, first];
    cached.ensure_searcher().unwrap();
    assert!(Arc::ptr_eq(&original.rowid_readers, &cached.rowid_readers));

    for cursor in [&mut original, &mut cached] {
        for pattern in [FTS_PATTERN_MATCH, FTS_PATTERN_COMBINED] {
            let mut hits = query_hits(cursor, pattern, "alpha", -1);
            hits.sort_by_key(|hit| hit.0);
            assert_eq!(
                hits.iter().map(|hit| hit.0).collect::<Vec<_>>(),
                [-7, 91, 400]
            );
            if pattern == FTS_PATTERN_COMBINED {
                assert!(hits.iter().all(|hit| hit.1 != Value::from_f64(0.0)));
            }
        }
        for query in ["\"alpha beta\"", "alpha AND gamma"] {
            assert_eq!(
                query_hits(cursor, FTS_PATTERN_MATCH, query, -1),
                vec![(-7, Value::from_i64(1))]
            );
        }
        assert!(query_hits(cursor, FTS_PATTERN_MATCH_LIMIT, "alpha", 0).is_empty());
        assert_eq!(
            query_hits(cursor, FTS_PATTERN_MATCH_LIMIT, "alpha", 1).len(),
            1
        );
    }

    let ranked = query_hits(&mut original, FTS_PATTERN_COMBINED_ORDERED, "alpha", -1);
    assert_eq!(
        ranked.iter().map(|hit| hit.0).collect::<Vec<_>>(),
        [91, 400, -7]
    );
    assert_eq!(
        query_hits(&mut cached, FTS_PATTERN_COMBINED_ORDERED_LIMIT, "alpha", 2),
        ranked[..2]
    );

    cached.segments[1].deleted.insert(0);
    cached.invalidate_snapshot_view();
    assert!(cached.rowid_readers.is_empty());
    let deleted = query_hits(&mut cached, FTS_PATTERN_COMBINED_ORDERED_LIMIT, "alpha", 1);
    assert_eq!(deleted[0].0, 400);
    assert!(!Arc::ptr_eq(&original.rowid_readers, &cached.rowid_readers));
    assert_eq!(
        query_hits(&mut original, FTS_PATTERN_COMBINED_ORDERED, "alpha", -1),
        ranked
    );

    let (replacement, _) = build_and_load_segment(&attachment, &[(999, "alpha")]);
    cached.segments = vec![replacement];
    cached.invalidate_snapshot_view();
    cached.build_snapshot_view(false).unwrap();
    assert_eq!(
        query_hits(&mut cached, FTS_PATTERN_MATCH, "alpha", -1),
        vec![(999, Value::from_i64(1))]
    );
}

#[test]
fn rowid_ordered_patterns_return_live_hits_in_rowid_order_with_scores() {
    let attachment = test_attachment();
    // The segments' rowid ranges overlap, and the largest rowid, 900, is
    // deleted, so the first segment's bound promises more than it holds.
    let (mut first, _) = build_and_load_segment(
        &attachment,
        &[(900, "alpha"), (-3, "alpha beta"), (40, "beta")],
    );
    first.deleted.insert(0);
    let (second, _) = build_and_load_segment(
        &attachment,
        &[(10, "alpha alpha"), (700, "alpha"), (-50, "alpha gamma")],
    );
    let (third, _) = build_and_load_segment(&attachment, &[(5, "alpha")]);
    let mut cursor = FtsCursor::new(&attachment);
    cursor.segments = vec![first, second, third];
    cursor.ensure_searcher().unwrap();

    let mut newest_first = query_hits(&mut cursor, FTS_PATTERN_COMBINED, "alpha", -1);
    newest_first.sort_by_key(|hit| std::cmp::Reverse(hit.0));
    assert_eq!(
        newest_first.iter().map(|hit| hit.0).collect::<Vec<_>>(),
        [700, 10, 5, -3, -50]
    );
    let oldest_first: Vec<_> = newest_first.iter().rev().cloned().collect();
    for limit in [1, 2, 4, 5, 6, -1] {
        let rows = usize::try_from(limit).map_or(5, |limit| limit.min(5));
        assert_eq!(
            query_hits(
                &mut cursor,
                FTS_PATTERN_COMBINED_ROWID_DESC_LIMIT,
                "alpha",
                limit
            ),
            newest_first[..rows],
            "newest first, LIMIT {limit}"
        );
        assert_eq!(
            query_hits(
                &mut cursor,
                FTS_PATTERN_COMBINED_ROWID_ASC_LIMIT,
                "alpha",
                limit
            ),
            oldest_first[..rows],
            "oldest first, LIMIT {limit}"
        );
    }
    assert!(query_hits(
        &mut cursor,
        FTS_PATTERN_COMBINED_ROWID_DESC_LIMIT,
        "alpha",
        0
    )
    .is_empty());
    assert!(query_hits(
        &mut cursor,
        FTS_PATTERN_COMBINED_ROWID_ASC_LIMIT,
        "delta",
        3
    )
    .is_empty());
}

#[test]
fn rowid_ordered_patterns_match_a_sloppy_phrase_as_the_scored_patterns_do() {
    let attachment = test_attachment();
    // The second document needs a slop of 2. Without scores, Tantivy matches
    // it anyway: for a phrase of three or more terms, its check of the last
    // term does not count the slop that the earlier terms used.
    let (segment, _) = build_and_load_segment(
        &attachment,
        &[(1, "alpha beta gamma"), (2, "alpha x beta x gamma")],
    );
    let mut cursor = FtsCursor::new(&attachment);
    cursor.segments = vec![segment];
    cursor.ensure_searcher().unwrap();

    let query = "\"alpha beta gamma\"~1";
    let scored = query_hits(&mut cursor, FTS_PATTERN_COMBINED, query, -1);
    assert_eq!(scored.iter().map(|hit| hit.0).collect::<Vec<_>>(), [1]);
    for pattern in [
        FTS_PATTERN_COMBINED_ROWID_DESC_LIMIT,
        FTS_PATTERN_COMBINED_ROWID_ASC_LIMIT,
    ] {
        assert_eq!(
            query_hits(&mut cursor, pattern, query, 5),
            scored,
            "pattern {pattern}"
        );
    }
}

fn query_hits(cursor: &mut FtsCursor, pattern: i64, query: &str, limit: i64) -> Vec<(i64, Value)> {
    let values = [
        Register::Value(Value::from_i64(pattern)),
        Register::Value(Value::from_text(query.to_owned())),
        Register::Value(Value::from_i64(limit)),
        Register::Value(Value::from_text("0,1".to_owned())),
    ];
    let mut hits = Vec::new();
    let mut next = cursor.query_start(&values).unwrap();
    while let IOResult::Done(true) = next {
        let IOResult::Done(Some(rowid)) = cursor.query_rowid().unwrap() else {
            panic!("query must have a rowid");
        };
        let IOResult::Done(score) = cursor.query_column(0).unwrap() else {
            panic!("query column must not yield");
        };
        hits.push((rowid, score));
        next = cursor.query_next().unwrap();
    }
    assert!(matches!(next, IOResult::Done(false)));
    hits
}

#[test]
fn text_term_range_is_prefix() {
    // A term range is how a query matches the words that start with a
    // prefix: the term dictionary is sorted, so `[pre TO prf}` holds exactly
    // the terms that start with `pre`.
    let attachment = test_attachment();
    let (first, _) = build_and_load_segment(
        &attachment,
        &[
            (1, "pre"),
            (2, "prefix"),
            (3, "pr"),
            (4, "prf"),
            (5, "apre"),
        ],
    );
    let (second, _) = build_and_load_segment(
        &attachment,
        &[(6, "Prelude pressure"), (7, "pressure"), (8, "pra prz")],
    );
    let mut cursor = FtsCursor::new(&attachment);
    cursor.segments = vec![first, second];
    for (query, expected) in [
        ("title:[pre TO prf}", &[1, 2, 6, 7][..]),
        // The column's tokenizer analyzes the bounds as it does the text.
        ("title:[PRE TO PRF}", &[1, 2, 6, 7]),
        ("title:[pre TO prf]", &[1, 2, 4, 6, 7]),
        ("title:{pre TO prf}", &[2, 6, 7]),
    ] {
        assert_eq!(matching_rowids(&mut cursor, query), expected, "{query}");
    }

    // Every match of a range has the same score, so a query ranks the exact
    // word first by adding it with a boost, and keeps the other matches.
    let hits = query_hits(&mut cursor, FTS_PATTERN_COMBINED, "title:[pre TO prf}", -1);
    assert_eq!(hits.len(), 4);
    assert!(
        hits.iter()
            .all(|hit| hit.1 == hits[0].1 && hit.1 != Value::from_f64(0.0)),
        "{hits:?}"
    );
    let ranked = query_hits(
        &mut cursor,
        FTS_PATTERN_COMBINED_ORDERED,
        "title:pre^2 title:[pre TO prf}",
        -1,
    );
    let mut rowids: Vec<i64> = ranked.iter().map(|hit| hit.0).collect();
    rowids.sort_unstable();
    assert_eq!(rowids, [1, 2, 6, 7], "{ranked:?}");
    assert_eq!(ranked[0].0, 1, "{ranked:?}");
    assert!(
        ranked[1..]
            .iter()
            .all(|hit| hit.1 == ranked[1].1 && hit.1.as_float() < ranked[0].1.as_float()),
        "{ranked:?}"
    );

    let values = [
        Register::Value(Value::from_i64(FTS_PATTERN_MATCH)),
        Register::Value(Value::from_text("title:[pre-fix TO prf}".to_owned())),
        Register::Value(Value::from_i64(-1)),
        Register::Value(Value::from_text("0,1".to_owned())),
    ];
    let Err(error) = cursor.query_start(&values) else {
        panic!("a bound that the tokenizer splits into two words must be an error");
    };
    assert!(
        error
            .to_string()
            .contains("Range query boundary cannot have multiple tokens"),
        "{error}"
    );

    cursor.segments[1].deleted.insert(1);
    cursor.invalidate_snapshot_view();
    assert_eq!(
        matching_rowids(&mut cursor, "title:[pre TO prf}"),
        [1, 2, 6]
    );
}

#[test]
fn rowid_range_in_query_string() {
    let attachment = test_attachment();
    let (first, _) = build_and_load_segment(&attachment, &[(-5, "x y z"), (1, "x"), (3, "x y")]);
    let (second, _) = build_and_load_segment(&attachment, &[(4, "y"), (7, "x x"), (10, "x")]);
    let mut cursor = FtsCursor::new(&attachment);
    cursor.segments = vec![first, second];
    for (query, expected) in [
        ("x AND rowid:[1 TO 7}", &[1, 3][..]),
        ("x AND rowid:{1 TO 7]", &[3, 7]),
        ("+x +rowid:{* TO 7}", &[-5, 1, 3]),
        ("x AND rowid:[-5 TO 1]", &[-5, 1]),
        ("x AND rowid:>=7", &[7, 10]),
        ("x AND rowid:<1", &[-5]),
        ("x AND rowid:[11 TO *]", &[]),
        // A range alone matches every row in it, whatever its text.
        ("rowid:[3 TO 4]", &[3, 4]),
    ] {
        assert_eq!(matching_rowids(&mut cursor, query), expected, "{query}");
    }

    // A rowid range adds the same score to every match, so the matches in
    // the range keep their order by relevance.
    let by_relevance = |scored_hits: Vec<(i64, Value)>| -> Vec<i64> {
        let mut ranked: Vec<(f64, i64)> = scored_hits
            .into_iter()
            .map(|(rowid, score)| (score.as_float(), rowid))
            .collect();
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        ranked.into_iter().map(|(_, rowid)| rowid).collect()
    };
    let all = by_relevance(query_hits(&mut cursor, FTS_PATTERN_COMBINED, "x", -1));
    let in_range = by_relevance(query_hits(
        &mut cursor,
        FTS_PATTERN_COMBINED,
        "+x +rowid:[1 TO 10}",
        -1,
    ));
    assert_eq!(
        in_range,
        all.into_iter()
            .filter(|rowid| (1..10).contains(rowid))
            .collect::<Vec<_>>()
    );

    cursor.segments[1].deleted.insert(2);
    cursor.invalidate_snapshot_view();
    assert_eq!(matching_rowids(&mut cursor, "x AND rowid:>=7"), [7]);
}

/// The rowids of the live documents that match `query`, in ascending order.
fn matching_rowids(cursor: &mut FtsCursor, query: &str) -> Vec<i64> {
    let mut rowids: Vec<i64> = query_hits(cursor, FTS_PATTERN_MATCH, query, -1)
        .into_iter()
        .map(|(rowid, _)| rowid)
        .collect();
    rowids.sort_unstable();
    rowids
}

#[test]
fn fts_write_errors_do_not_infer_out_of_memory_from_the_message() {
    let directory = BuildDirectory::default();
    let other = std::io::Error::other("memory allocation failed");
    assert!(matches!(
        directory.write_error(other.into(), "FTS build"),
        LimboError::InternalError(message) if message == "FTS build: An IO error occurred: 'memory allocation failed'"
    ));
}

#[cfg(nightly)]
mod allocation_failures {
    use super::*;
    use crate::alloc::{AllocError, ApiAllocator, Global, Layout};
    use std::io::{ErrorKind, Write};
    use std::ptr::NonNull;
    use std::sync::atomic::AtomicIsize;
    use tantivy::directory::{Directory, TerminatingWrite};

    #[test]
    fn atomic_write_failure_preserves_previous_metadata() {
        let allocator = FailingAllocator {
            #[cfg(feature = "allocation_metric")]
            expected_site: Some(crate::alloc::FtsAllocationSite::AtomicMetadata.into()),
            ..Default::default()
        };
        let directory = BuildDirectory::new(DynAllocator::new(allocator.clone()));
        let path = std::path::Path::new("meta.json");

        allocator.fail_after(0);
        assert_eq!(
            directory.atomic_write(path, b"first").unwrap_err().kind(),
            ErrorKind::OutOfMemory
        );
        assert!(!directory.exists(path).unwrap());
        directory.atomic_write(path, b"first").unwrap();

        allocator.fail_after(0);
        assert_eq!(
            directory
                .atomic_write(path, b"replacement")
                .unwrap_err()
                .kind(),
            ErrorKind::OutOfMemory
        );
        assert_eq!(directory.atomic_read(path).unwrap(), b"first");
        directory.atomic_write(path, b"replacement").unwrap();
        assert_eq!(directory.atomic_read(path).unwrap(), b"replacement");
    }

    #[test]
    fn capture_growth_failure_preserves_bytes_and_does_not_publish() {
        let allocator = FailingAllocator {
            #[cfg(feature = "allocation_metric")]
            expected_site: Some(crate::alloc::FtsAllocationSite::CaptureBuffer.into()),
            ..Default::default()
        };
        let directory = BuildDirectory::new(DynAllocator::new(allocator.clone()));
        let path = std::path::Path::new("segment.idx");
        let mut writer = directory.open_write(path).unwrap();
        writer.get_mut().write_all(b"prefix").unwrap();

        allocator.fail_after(0);
        let suffix = [37; 16_384];
        assert_eq!(
            writer.get_mut().write_all(&suffix).unwrap_err().kind(),
            ErrorKind::OutOfMemory
        );
        assert!(!directory.exists(path).unwrap());
        writer.get_mut().write_all(b"suffix").unwrap();
        writer.terminate().unwrap();
        let captured = directory.captured_files();
        assert_eq!(captured[path].as_slice(), b"prefixsuffix");
        let read = directory
            .get_file_handle(path)
            .unwrap()
            .read_bytes(2..8)
            .unwrap();
        assert_eq!(read.as_slice(), b"efixsu");
        assert_eq!(read.as_slice().as_ptr(), captured[path][2..].as_ptr());

        let abandoned = std::path::Path::new("abandoned.idx");
        let mut writer = directory.open_write(abandoned).unwrap();
        writer.get_mut().write_all(b"partial").unwrap();
        allocator.fail_after(0);
        assert!(writer.get_mut().write_all(&suffix).is_err());
        drop(writer);
        assert!(!directory.exists(abandoned).unwrap());
    }

    #[test]
    fn chunk_assembly_failure_returns_oom_and_retry_reads_the_same_bytes() {
        let allocator = FailingAllocator {
            #[cfg(feature = "allocation_metric")]
            expected_site: Some(crate::alloc::FtsAllocationSite::AssembleBuffer.into()),
            ..Default::default()
        };
        let path = std::path::Path::new("segment.term");
        let chunks = HashMap::from_iter([(0, vec![1, 2, 3]), (1, vec![4, 5])]);
        let dyn_allocator = DynAllocator::new(allocator.clone());

        allocator.fail_after(0);
        assert!(matches!(
            assemble_chunks(path, chunks.clone(), &dyn_allocator),
            Err(LimboError::OutOfMemory)
        ));
        assert_eq!(
            assemble_chunks(path, chunks, &dyn_allocator)
                .unwrap()
                .as_slice(),
            &[1, 2, 3, 4, 5]
        );
    }

    #[test]
    fn snapshot_metadata_failure_returns_oom() {
        let allocator = FailingAllocator {
            #[cfg(feature = "allocation_metric")]
            expected_site: Some(crate::alloc::FtsAllocationSite::SnapshotMetadata.into()),
            ..Default::default()
        };
        let dyn_allocator = DynAllocator::new(allocator.clone());
        let attachment = test_attachment();
        let scratch = attachment.shared.scratch_index(&attachment.schema).unwrap();
        allocator.fail_after(0);
        assert!(matches!(
            synthesize_meta_json(&scratch, &attachment.schema, &[], &dyn_allocator),
            Err(LimboError::OutOfMemory)
        ));
        let meta_json =
            synthesize_meta_json(&scratch, &attachment.schema, &[], &dyn_allocator).unwrap();
        let directory = SnapshotDirectory::new(HashMap::default(), meta_json);
        let bytes = directory
            .atomic_read(std::path::Path::new("meta.json"))
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed["segments"], serde_json::json!([]));
    }

    #[test]
    fn snapshot_tombstone_failure_returns_oom() {
        let allocator = FailingAllocator {
            #[cfg(feature = "allocation_metric")]
            expected_site: Some(crate::alloc::FtsAllocationSite::SnapshotTombstone.into()),
            ..Default::default()
        };
        let dyn_allocator = DynAllocator::new(allocator.clone());
        let deleted = std::collections::BTreeSet::from([0, 64, 129]);

        allocator.fail_after(0);
        assert!(matches!(
            alive_bitset_bytes(130, &deleted, &dyn_allocator),
            Err(LimboError::OutOfMemory)
        ));
        let body = alive_bitset_bytes(130, &deleted, &dyn_allocator).unwrap();
        allocator.fail_after(0);
        assert!(matches!(
            with_tantivy_footer(body),
            Err(LimboError::OutOfMemory)
        ));
        let body = alive_bitset_bytes(130, &deleted, &dyn_allocator).unwrap();
        let body_len = body.len();
        let crc = crc32fast::hash(&body);
        let bytes = with_tantivy_footer(body).unwrap();
        let expected_body = [
            130u32.to_le_bytes().as_slice(),
            (u64::MAX - 1).to_le_bytes().as_slice(),
            (u64::MAX - 1).to_le_bytes().as_slice(),
            1u64.to_le_bytes().as_slice(),
        ]
        .concat();
        assert_eq!(&bytes[..body_len], expected_body);
        assert_eq!(&bytes[bytes.len() - 4..], &1337u32.to_le_bytes());
        let footer_len =
            u32::from_le_bytes(bytes[bytes.len() - 8..bytes.len() - 4].try_into().unwrap())
                as usize;
        let footer: serde_json::Value =
            serde_json::from_slice(&bytes[body_len..body_len + footer_len]).unwrap();
        assert_eq!(footer["crc"], crc);
        assert_eq!(
            footer["version"],
            serde_json::to_value(tantivy::version()).unwrap()
        );
    }

    #[derive(Clone)]
    struct FailingAllocator {
        remaining: Arc<AtomicIsize>,
        allocations: Arc<AtomicUsize>,
        #[cfg(feature = "allocation_metric")]
        expected_site: Option<crate::alloc::AllocationSite>,
    }

    impl Default for FailingAllocator {
        fn default() -> Self {
            Self {
                remaining: Arc::new(AtomicIsize::new(-1)),
                allocations: Arc::new(AtomicUsize::new(0)),
                #[cfg(feature = "allocation_metric")]
                expected_site: None,
            }
        }
    }

    impl FailingAllocator {
        fn fail_after(&self, allocations: usize) {
            self.remaining
                .store(allocations.try_into().unwrap(), Ordering::Relaxed);
        }
    }

    unsafe impl ApiAllocator for FailingAllocator {
        fn allocate(&self, layout: Layout) -> std::result::Result<NonNull<[u8]>, AllocError> {
            #[cfg(feature = "allocation_metric")]
            if let Some(expected) = self.expected_site {
                assert_eq!(crate::alloc::current_allocation_site(), Some(expected));
            }
            self.allocations.fetch_add(1, Ordering::Relaxed);
            let previous =
                self.remaining
                    .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                        (remaining >= 0).then(|| remaining - 1)
                    });
            if previous == Ok(0) {
                return Err(AllocError);
            }
            Global.allocate(layout)
        }

        unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
            unsafe { Global.deallocate(ptr, layout) }
        }
    }
}
