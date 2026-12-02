use crate::alloc::Arc;
use crate::ast::{self, TableInternalId};
use crate::namespace::{NamespaceId, NamespaceRef};
use crate::schema::Column;
use crate::translate::collate::CollationSeq;
use crate::translate::expr::{emit_stored_column, emit_table_column};
use crate::vdbe::builder::SelfTableContext;
use crate::{
    schema::{BTreeTable, Index, Schema, Table},
    translate::{
        emitter::Resolver,
        expr::{
            bound_to_table, translate_check_constraint_jumps, translate_condition_expr,
            translate_expr_no_constant_opt, ConditionMetadata, NoConstantOptReason,
        },
        plan::{ColumnUsedMask, IterationDirection, JoinedTable, Operation, Scan, TableReferences},
    },
    vdbe::{
        builder::{CursorKey, CursorType, ProgramBuilder},
        insn::{CmpInsFlags, Insn, IntegrityCkCoverage, IntegrityCkData},
        BranchOffset, CursorID,
    },
    HashSet,
};
use crate::{types::StrictType, Result};

/// Maximum number of errors to report with integrity check. If we exceed this number we will
/// short circuit the procedure and return early to not waste time. SQLite uses 100 as default.
pub const MAX_INTEGRITY_CHECK_ERRORS: usize = 100;

/// What an integrity check reads.
#[derive(Debug)]
pub enum IntegrityCheckScope {
    /// Every table and index of the database, its freelist, and whether each page of the file
    /// is used exactly once.
    Database,
    /// One table and its indexes: SQLite's partial integrity check,
    /// `PRAGMA integrity_check(<table>)`. The pages of the other tables are not read, so the
    /// check cannot report pages that no table uses or that two tables share, and it reads the
    /// freelist only when the table is `sqlite_schema`.
    Table {
        namespace: NamespaceId,
        /// The root page of the table's B-tree as the connection's schema has it, or `None` for
        /// a view or a virtual table, which has no B-tree. The check finds the table by this
        /// root, not by its name: under MVCC the B-tree pass reads the file's schema, which
        /// still has the committed name of a table that the transaction renamed.
        root_page: Option<i64>,
    },
}

enum BoundIndexColumn {
    Column(usize),
    Expr(Box<ast::Expr>),
}

struct BoundIntegrityIndex {
    index: crate::sync::Arc<Index>,
    cursor_id: usize,
    expected_count_reg: usize,
    where_expr: Option<ast::Expr>,
    columns: Vec<BoundIndexColumn>,
    unique_nullable: Vec<bool>,
}

/// Translate PRAGMA integrity_check, or PRAGMA quick_check when `quick` is set.
pub fn translate_integrity_check(
    program: &mut ProgramBuilder,
    resolver: &Resolver,
    database_id: usize,
    scope: &IntegrityCheckScope,
    max_errors: usize,
    quick: bool,
    connection: &crate::Connection,
) -> crate::Result<()> {
    match connection.mv_store_for_db(database_id) {
        Some(mv_store) => {
            // Integrity checks read the target's physical file. Its root pages match the
            // shared MVCC schema, not a connection's potentially older transaction snapshot.
            // Row checks read through the transaction, so they only cover the objects that
            // this transaction can still see.
            let file_schema = connection.clone_shared_schema(database_id);
            resolver.with_schema(database_id, |connection_schema| {
                translate_integrity_check_for_schema(
                    &file_schema,
                    connection_schema,
                    program,
                    resolver,
                    database_id,
                    scope,
                    max_errors,
                    quick,
                    Some(mv_store.as_ref()),
                )
            })
        }
        None => resolver.with_schema(database_id, |schema| {
            translate_integrity_check_for_schema(
                schema,
                schema,
                program,
                resolver,
                database_id,
                scope,
                max_errors,
                quick,
                None,
            )
        }),
    }
}

fn emit_integrity_result_row(program: &mut ProgramBuilder, registers: &Registers) {
    program.emit_int(1, registers.had_error);
    program.emit_result_row(registers.message, 1);

    let continue_label = program.allocate_label();
    program.emit_insn(Insn::IfPos {
        reg: registers.remaining_errors,
        target_pc: continue_label,
        decrement_by: 1,
    });
    program.emit_insn(Insn::Halt {
        constraint_info: None,
        err_code: 0,
        on_error: None,
        description_reg: None,
        description: String::new(),
    });
    program.preassign_label_to_next_insn(continue_label);
}

fn emit_row_missing_from_index_error(
    program: &mut ProgramBuilder,
    registers: &Registers,
    row_number_reg: usize,
    index_name: &str,
) {
    program.emit_string8("row ".to_string(), registers.message);
    program.emit_insn(Insn::Concat {
        lhs: registers.message,
        rhs: row_number_reg,
        dest: registers.message,
    });
    program.emit_string8(" missing from index ".to_string(), registers.scratch);
    program.emit_insn(Insn::Concat {
        lhs: registers.message,
        rhs: registers.scratch,
        dest: registers.message,
    });
    program.emit_string8(index_name.to_string(), registers.scratch);
    program.emit_insn(Insn::Concat {
        lhs: registers.message,
        rhs: registers.scratch,
        dest: registers.message,
    });
    emit_integrity_result_row(program, registers);
}

#[expect(clippy::too_many_arguments)]
fn translate_integrity_check_for_schema(
    schema: &Schema,
    connection_schema: &Schema,
    program: &mut ProgramBuilder,
    resolver: &Resolver,
    database_id: usize,
    scope: &IntegrityCheckScope,
    max_errors: usize,
    quick: bool,
    mv_store: Option<&crate::MvStore>,
) -> crate::Result<()> {
    // 1) Run low-level btree/freelist/overflow verification first. This mirrors
    // SQLite's OP_IntegrityCk front-pass and can already emit corruption errors
    // before any row-by-row semantic checks run.
    let tables = checked_tables(schema, scope, mv_store);
    let mut root_pages = resolved_root_pages(schema, &tables, mv_store, scope);
    let connection_root_pages: HashSet<i64> = resolved_root_pages(
        connection_schema,
        &checked_tables(connection_schema, scope, mv_store),
        mv_store,
        scope,
    )
    .into_iter()
    .collect();

    let passive = mv_store.is_some_and(|mv_store| mv_store.uses_passive_checkpoint());
    let mut dropped_roots = Vec::new();
    // The B-trees of dropped objects belong to no table, so a check of one table
    // does not walk them.
    if let IntegrityCheckScope::Database = scope {
        let live_root_pages: HashSet<i64> = root_pages.iter().copied().collect();
        for &dropped_root in &schema.dropped_root_pages {
            if live_root_pages.contains(&dropped_root) {
                continue;
            }
            if passive {
                dropped_roots.push(dropped_root);
            } else {
                root_pages.push(dropped_root);
            }
        }
    }

    let registers = Registers::init(program, max_errors);

    // As SQLite's sqlite3BtreeIntegrityCheck, a check of one table walks the freelist only
    // when the table's root is page 1, as sqlite_schema's is; the table's root comes first.
    let coverage = match scope {
        IntegrityCheckScope::Database => IntegrityCkCoverage::Full,
        IntegrityCheckScope::Table { .. } if root_pages.first() == Some(&1) => {
            IntegrityCkCoverage::PartialWithFreelist
        }
        IntegrityCheckScope::Table { .. } => IntegrityCkCoverage::Partial,
    };
    program.emit_insn(Insn::IntegrityCk {
        data: Box::new(IntegrityCkData {
            db: database_id,
            max_errors,
            roots: root_pages,
            dropped_roots,
            coverage,
            message_register: registers.message,
        }),
    });

    let no_structural_error_label = program.allocate_label();
    program.emit_insn(Insn::IsNull {
        reg: registers.message,
        target_pc: no_structural_error_label,
    });

    let database_name = resolver
        .namespace_name(database_id)
        .expect("resolved integrity-check database must still exist");
    program.emit_string8(
        format!("*** in database {database_name} ***\n"),
        registers.scratch,
    );
    program.emit_insn(Insn::Concat {
        lhs: registers.scratch,
        rhs: registers.message,
        dest: registers.message,
    });
    emit_integrity_result_row(program, &registers);
    program.preassign_label_to_next_insn(no_structural_error_label);

    // 2) For each ordinary btree table, scan every row and validate:
    //    - NOT NULL constraints
    //    - CHECK constraints
    //    - index membership/uniqueness (integrity_check only)
    //    - index cardinality cross-checks
    for (namespace, table) in tables {
        let Table::BTree(btree_table) = table.as_ref() else {
            continue;
        };

        if btree_table.root_page <= 0 || !connection_root_pages.contains(&btree_table.root_page) {
            continue;
        }

        let table_ref_id = program.table_reference_counter.next();
        let table_cursor_id = program.alloc_cursor_id_keyed(
            CursorKey::table(table_ref_id),
            CursorType::BTreeTable(btree_table.clone()),
        );
        program.emit_insn(Insn::OpenRead {
            cursor_id: table_cursor_id,
            root_page: btree_table.root_page,
            db: database_id,
        });

        let table_namespace = NamespaceRef {
            database_id,
            id: namespace,
        };
        let bind = |expr: &ast::Expr| bound_to_table(expr, table_ref_id);
        let table_references = TableReferences::new(
            vec![JoinedTable {
                op: Operation::Scan(Scan::BTreeTable {
                    iter_dir: IterationDirection::Forwards,
                    index: None,
                }),
                unmatched_right_rows_plan: None,
                table: Table::BTree(btree_table.clone()),
                identifier: btree_table.name.to_ascii_lowercase(),
                has_alias: false,
                internal_id: table_ref_id,
                join_info: None,
                col_used_mask: ColumnUsedMask::default(),
                column_use_counts: Vec::new(),
                expression_index_usages: Vec::new(),
                namespace: table_namespace,
                indexed: None,
                plan_estimate: None,
                row_filter: None,
            }],
            vec![],
        );

        let mut bound_indexes = Vec::new();
        for index in schema.get_indices(namespace, btree_table.name.as_str()) {
            if index.root_page <= 0 || !connection_root_pages.contains(&index.root_page) {
                continue;
            }

            let cursor_id = program.alloc_cursor_index(None, index)?;
            program.emit_insn(Insn::OpenRead {
                cursor_id,
                root_page: index.root_page,
                db: database_id,
            });

            let expected_count_reg = program.alloc_register();
            program.emit_int(0, expected_count_reg);

            let where_expr = index.bound_where_clause().map(bind);

            let mut columns = Vec::with_capacity(index.columns.len());
            let mut unique_nullable = Vec::with_capacity(index.columns.len());
            for (pos, col) in index.columns.iter().enumerate() {
                if let Some(expr) = index.bound_key_expr(pos) {
                    columns.push(BoundIndexColumn::Expr(Box::new(bind(expr))));
                    unique_nullable.push(true);
                } else {
                    columns.push(BoundIndexColumn::Column(col.pos_in_table));
                    unique_nullable.push(!btree_table.columns()[col.pos_in_table].notnull());
                }
            }

            bound_indexes.push(BoundIntegrityIndex {
                index: index.clone(),
                cursor_id,
                expected_count_reg,
                where_expr,
                columns,
                unique_nullable,
            });
        }

        let mut bound_checks = Vec::with_capacity(btree_table.check_constraints.len());
        for check in &btree_table.check_constraints {
            bound_checks.push(bind(check.bound_expr()));
        }

        let row_number_reg = program.alloc_register();
        program.emit_int(0, row_number_reg);

        let table_empty_label = program.allocate_label();
        let loop_start_label = program.allocate_label();

        program.emit_insn(Insn::Rewind {
            cursor_id: table_cursor_id,
            pc_if_empty: table_empty_label,
        });
        program.preassign_label_to_next_insn(loop_start_label);

        program.emit_insn(Insn::AddImm {
            register: row_number_reg,
            value: 1,
        });

        let type_check_table = BTreeTable::type_check_table_ref(btree_table, schema);
        // check for NOT NULL columns, plus all non-IPK columns in strict tables
        let checked_columns = btree_table
            .columns()
            .iter()
            .enumerate()
            .filter(|(_, c)| !c.is_rowid_alias()) // nothing to check on IPK cols
            .filter(|(_, c)| c.notnull() || btree_table.is_strict)
            .map(|(idx, col)| (idx, col, &type_check_table.columns()[idx]))
            .collect::<Vec<_>>();

        for (idx, col, type_check_col) in &checked_columns {
            let col_reg = emit_checked_column(
                program,
                resolver,
                table_cursor_id,
                table_ref_id,
                &table_references,
                col,
                *idx,
            )?;

            let col_name = col.name.as_deref().unwrap_or("");
            // As in SQLite, a NULL in a NOT NULL column is reported once and
            // skips the type check: a stored NaN reads as NULL but has the
            // REAL serial type, so the type check would report it again.
            let column_checked = program.allocate_label();
            if col.notnull() {
                emit_notnull_check(
                    program,
                    &registers,
                    btree_table,
                    col_name,
                    col_reg,
                    btree_table.is_strict.then_some(column_checked),
                );
            }
            if btree_table.is_strict {
                // A stored column is checked by its serial type, as SQLite
                // does: a NaN REAL reads into the register as NULL.
                let stored_column = (!col.is_virtual_generated()).then(|| {
                    (
                        table_cursor_id,
                        btree_table.logical_to_physical_column(*idx),
                    )
                });
                emit_strict_type_check(
                    program,
                    &registers,
                    btree_table,
                    type_check_col,
                    col_name,
                    col_reg,
                    stored_column,
                )?;
            }
            program.preassign_label_to_next_insn(column_checked);
        }

        for check_expr in &bound_checks {
            let check_ok = program.allocate_label();
            // A CHECK constraint passes when it is TRUE or NULL. Only FALSE
            // is a violation.
            translate_check_constraint_jumps(
                program,
                &table_references,
                check_expr,
                check_ok,
                resolver,
            )?;
            program.emit_string8(
                format!(
                    "CHECK constraint failed in {}",
                    btree_table.name.to_ascii_lowercase()
                ),
                registers.message,
            );
            emit_integrity_result_row(program, &registers);
            program.preassign_label_to_next_insn(check_ok);
        }

        for bound_index in &bound_indexes {
            let skip_current_index = program.allocate_label();

            if let Some(where_expr) = bound_index.where_expr.as_ref() {
                let where_failed = skip_current_index;
                let where_true_fallthrough = program.allocate_label();
                translate_condition_expr(
                    program,
                    &table_references,
                    where_expr,
                    ConditionMetadata {
                        // For partial indexes, rows that evaluate predicate to FALSE/NULL
                        // are not part of the index and must be skipped.
                        jump_if_condition_is_true: false,
                        jump_target_when_true: where_true_fallthrough,
                        jump_target_when_false: where_failed,
                        jump_target_when_null: where_failed,
                    },
                    resolver,
                )?;
                program.preassign_label_to_next_insn(where_true_fallthrough);
            }

            // Count rows that are expected to appear in this index. For partial
            // indexes this is only rows where the predicate is true.
            program.emit_insn(Insn::AddImm {
                register: bound_index.expected_count_reg,
                value: 1,
            });

            let key_start_reg = program.alloc_registers(bound_index.columns.len() + 1);
            for (i, col) in bound_index.columns.iter().enumerate() {
                let target = key_start_reg + i;
                match col {
                    BoundIndexColumn::Column(pos) => {
                        emit_table_column(
                            program,
                            table_cursor_id,
                            table_ref_id,
                            &table_references,
                            &btree_table.columns()[*pos],
                            *pos,
                            target,
                            resolver,
                        )?;
                    }
                    BoundIndexColumn::Expr(expr) => {
                        let self_table_context =
                            table_references.joined_tables().first().map(|jt| {
                                SelfTableContext::ForSelect {
                                    table_ref_id: jt.internal_id,
                                    referenced_tables: table_references.clone(),
                                }
                            });

                        resolver.with_self_table_context(
                            program,
                            self_table_context.as_ref(),
                            |program, _| {
                                translate_expr_no_constant_opt(
                                    program,
                                    Some(&table_references),
                                    expr,
                                    target,
                                    resolver,
                                    NoConstantOptReason::RegisterReuse,
                                )?;
                                Ok(())
                            },
                        )?;
                    }
                }
            }

            let rowid_reg = key_start_reg + bound_index.columns.len();
            program.emit_insn(Insn::RowId {
                cursor_id: table_cursor_id,
                dest: rowid_reg,
            });

            if !quick {
                let found_label = program.allocate_label();
                // Verify the table row has a matching index entry (key columns + rowid).
                program.emit_insn(Insn::Found {
                    cursor_id: bound_index.cursor_id,
                    target_pc: found_label,
                    record_reg: key_start_reg,
                    num_regs: bound_index.columns.len() + 1,
                });
                //TODO these 3 registers are always used together, need to package them in a struct
                emit_row_missing_from_index_error(
                    program,
                    &registers,
                    row_number_reg,
                    bound_index.index.name.as_str(),
                );
                program.preassign_label_to_next_insn(found_label);

                if bound_index.index.unique {
                    // This intentionally runs even after a "missing from index"
                    // report above. SQLite does the same: a single corrupt row
                    // can violate multiple invariants and each should be
                    // independently reportable.
                    //
                    // Uniqueness rule matches SQLite:
                    //   unique key is valid if any key column is NULL, OR
                    //   the next index entry is strictly greater on key columns.
                    let unique_ok = program.allocate_label();
                    for (i, is_nullable) in bound_index.unique_nullable.iter().enumerate() {
                        if *is_nullable {
                            program.emit_insn(Insn::IsNull {
                                reg: key_start_reg + i,
                                target_pc: unique_ok,
                            });
                        }
                    }

                    let next_exists = program.allocate_label();
                    program.emit_insn(Insn::Next {
                        cursor_id: bound_index.cursor_id,
                        pc_if_next: next_exists,
                        fullscan: false,
                        is_index: false,
                    });
                    program.emit_insn(Insn::Goto {
                        target_pc: unique_ok,
                    });
                    program.preassign_label_to_next_insn(next_exists);

                    program.emit_insn(Insn::IdxGT {
                        cursor_id: bound_index.cursor_id,
                        start_reg: key_start_reg,
                        num_regs: bound_index.columns.len(),
                        target_pc: unique_ok,
                    });
                    program.emit_string8(
                        format!(
                            "non-unique entry in index {}",
                            bound_index.index.name.as_str()
                        ),
                        registers.message,
                    );
                    emit_integrity_result_row(program, &registers);
                    program.preassign_label_to_next_insn(unique_ok);
                }
            }
            program.preassign_label_to_next_insn(skip_current_index);
        }

        program.emit_insn(Insn::Next {
            cursor_id: table_cursor_id,
            pc_if_next: loop_start_label,
            fullscan: false,
            is_index: false,
        });
        program.preassign_label_to_next_insn(table_empty_label);

        for bound_index in &bound_indexes {
            if bound_index.where_expr.is_none() {
                let actual_count_reg = program.alloc_register();
                program.emit_insn(Insn::Count {
                    cursor_id: bound_index.cursor_id,
                    target_reg: actual_count_reg,
                    exact: true,
                });

                let counts_match = program.allocate_label();
                program.emit_insn(Insn::Eq {
                    lhs: actual_count_reg,
                    rhs: bound_index.expected_count_reg,
                    target_pc: counts_match,
                    flags: CmpInsFlags::default(),
                    collation: CollationSeq::for_internal_values(),
                });
                program.emit_string8(
                    format!(
                        "wrong # of entries in index {}",
                        bound_index.index.name.as_str()
                    ),
                    registers.message,
                );
                emit_integrity_result_row(program, &registers);
                program.preassign_label_to_next_insn(counts_match);
            }

            program.emit_insn(Insn::Close {
                cursor_id: bound_index.cursor_id,
            });
        }

        program.emit_insn(Insn::Close {
            cursor_id: table_cursor_id,
        });
    }

    let has_errors_label = program.allocate_label();
    program.emit_insn(Insn::If {
        reg: registers.had_error,
        target_pc: has_errors_label,
        jump_if_null: false,
    });
    program.emit_string8("ok".to_string(), registers.message);
    program.emit_result_row(registers.message, 1);
    program.preassign_label_to_next_insn(has_errors_label);

    let column_name = if quick {
        "quick_check"
    } else {
        "integrity_check"
    };
    program.add_pragma_result_column(column_name.into());

    Ok(())
}

/// The root pages of the B-trees of `tables` and their indexes, and for the whole database
/// those of the materialized views that an incompatible storage version wrote.
fn resolved_root_pages(
    schema: &Schema,
    tables: &[(NamespaceId, Arc<Table>)],
    mv_store: Option<&crate::MvStore>,
    scope: &IntegrityCheckScope,
) -> Vec<i64> {
    let mut root_pages = Vec::new();

    // integrity_check verifies the physical file, so a placeholder (negative) root for an
    // object a passive checkpoint has since materialized must be resolved to its real page.
    let resolve_root = |root_page: i64| resolve_root_page(mv_store, root_page);

    for &(namespace, ref table) in tables {
        if let Table::BTree(btree_table) = table.as_ref() {
            let table_root = resolve_root(btree_table.root_page);
            if table_root < 0 {
                continue;
            }
            root_pages.push(table_root);
            for index in
                schema.indices_including_backing(namespace, &btree_table.name.to_ascii_lowercase())
            {
                let index_root = resolve_root(index.root_page);
                if index_root > 0 {
                    root_pages.push(index_root);
                }
            }
        }
    }

    // A materialized view created by an incompatible (older) storage version
    // has no `Table::BTree` entry above: it is deliberately kept out of
    // `schema.tables` so reads and writes still fail with the "DROP and
    // recreate" error instead of touching storage this build cannot
    // interpret. Its btree still owns a real page, though, so it must be
    // counted here or the structural pass below reports it as orphaned.
    // A check of one table does not report orphaned pages, so it leaves
    // such views out.
    if let IntegrityCheckScope::Database = scope {
        for root_page in schema
            .namespace_ids()
            .flat_map(|namespace| schema.incompatible_materialized_view_roots(namespace))
        {
            let view_root = resolve_root(root_page);
            if view_root > 0 {
                root_pages.push(view_root);
            }
        }
    }

    root_pages
}

/// The tables of `schema` that `scope` covers, with their namespaces: every table of the
/// database, or the table whose B-tree has the scope's root page together with the tables
/// that its index methods keep their data in.
fn checked_tables(
    schema: &Schema,
    scope: &IntegrityCheckScope,
    mv_store: Option<&crate::MvStore>,
) -> Vec<(NamespaceId, Arc<Table>)> {
    let (namespace, root_page) = match *scope {
        IntegrityCheckScope::Database => {
            return schema
                .namespace_ids()
                .flat_map(|namespace| {
                    schema
                        .tables(namespace)
                        .map(move |table| (namespace, Arc::clone(table)))
                })
                .collect();
        }
        IntegrityCheckScope::Table {
            namespace,
            root_page: Some(root_page),
        } => (namespace, resolve_root_page(mv_store, root_page)),
        IntegrityCheckScope::Table {
            root_page: None, ..
        } => return Vec::new(),
    };
    // The schema has no index by root page, so the table is looked for among the tables of
    // its namespace. Under MVCC the file's schema and the transaction's can differ in their
    // namespaces, and `Schema::tables` expects the namespace to exist. Both roots are
    // resolved: the transaction's schema can still have the placeholder root of a table that
    // a checkpoint has since written to the file.
    if !schema.has_namespace(namespace) {
        return Vec::new();
    }
    let found = schema
        .tables(namespace)
        .find_map(|table| match table.as_ref() {
            Table::BTree(btree_table)
                if resolve_root_page(mv_store, btree_table.root_page) == root_page =>
            {
                Some((table, btree_table))
            }
            _ => None,
        });
    let Some((table, btree_table)) = found else {
        return Vec::new();
    };
    let mut tables = vec![(namespace, Arc::clone(table))];
    // An index method such as `fts` keeps its data in tables of its own, which core creates
    // in the root namespace. They hold the B-trees of the table's index, so they are checked
    // with the table, as the B-trees of its other indexes are.
    for method in schema
        .get_indices(namespace, btree_table.name.as_str())
        .filter_map(|index| index.index_method.as_ref())
    {
        for backing_table in method.backing_schema().tables {
            if let Some(backing_table) =
                schema.get_table(NamespaceId::ROOT, &backing_table.table_name())
            {
                tables.push((NamespaceId::ROOT, backing_table));
            }
        }
    }
    tables
}

/// The page of the file that `root_page` names. Under MVCC a negative root is the placeholder
/// of an object that a checkpoint may since have written to the file.
fn resolve_root_page(mv_store: Option<&crate::MvStore>, root_page: i64) -> i64 {
    mv_store.map_or(root_page, |mv_store| mv_store.resolve_root_page(root_page))
}

struct Registers {
    message: usize,
    scratch: usize,
    had_error: usize,
    remaining_errors: usize,
}

impl Registers {
    fn init(program: &mut ProgramBuilder, max_errors: usize) -> Self {
        let remaining_errors = program.alloc_register();
        let had_error = program.alloc_register();
        let message = program.alloc_register();
        let scratch = program.alloc_register();

        program.emit_int(max_errors.saturating_sub(1) as i64, remaining_errors);
        program.emit_int(0, had_error);

        Self {
            message,
            scratch,
            had_error,
            remaining_errors,
        }
    }
}

fn emit_strict_type_check(
    program: &mut ProgramBuilder,
    registers: &Registers,
    btree_table: &Arc<BTreeTable>,
    type_check_col: &Column,
    col_name: &str,
    col_reg: usize,
    stored_column: Option<(CursorID, usize)>,
) -> Result<()> {
    let value_type = match type_check_col.strict_type(&btree_table.name)? {
        StrictType::Stores(storage_class) => storage_class.value_type(),
        StrictType::Any => return Ok(()),
    };

    let type_ok = program.allocate_label();
    program.emit_insn(Insn::IsType {
        reg: col_reg,
        column: stored_column,
        target_pc: type_ok,
        value_type,
    });
    program.emit_string8(
        format!(
            "non-{} value in {}.{}",
            type_check_col.ty_str.to_ascii_uppercase(),
            btree_table.name.to_ascii_lowercase(),
            col_name
        ),
        registers.message,
    );
    emit_integrity_result_row(program, registers);
    program.preassign_label_to_next_insn(type_ok);
    Ok(())
}

/// Reports a NULL in `col_reg`. After the report, jumps to `after_type_check`
/// when it is given, so the column's type check does not run.
fn emit_notnull_check(
    program: &mut ProgramBuilder,
    registers: &Registers,
    btree_table: &Arc<BTreeTable>,
    col_name: &str,
    col_reg: usize,
    after_type_check: Option<BranchOffset>,
) {
    let not_null_ok = program.allocate_label();
    program.emit_insn(Insn::NotNull {
        reg: col_reg,
        target_pc: not_null_ok,
    });
    program.emit_string8(
        format!(
            "NULL value in {}.{}",
            btree_table.name.to_ascii_lowercase(),
            col_name
        ),
        registers.message,
    );
    emit_integrity_result_row(program, registers);
    if let Some(after_type_check) = after_type_check {
        program.emit_insn(Insn::Goto {
            target_pc: after_type_check,
        });
    }
    program.preassign_label_to_next_insn(not_null_ok);
}

/// Reads a column as it is stored. A virtual column is computed and encoded,
/// so it gets the same checks as a stored column.
fn emit_checked_column(
    program: &mut ProgramBuilder,
    resolver: &Resolver,
    table_cursor_id: usize,
    table_ref_id: TableInternalId,
    table_references: &TableReferences,
    column: &Column,
    column_index: usize,
) -> crate::Result<usize> {
    let col_value_reg = program.alloc_register();
    if column.is_virtual_generated() {
        emit_table_column(
            program,
            table_cursor_id,
            table_ref_id,
            table_references,
            column,
            column_index,
            col_value_reg,
            resolver,
        )?;
    } else {
        emit_stored_column(
            program,
            table_cursor_id,
            column_index,
            col_value_reg,
            resolver,
        )?;
    }
    Ok(col_value_reg)
}
