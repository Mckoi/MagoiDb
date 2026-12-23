//! Exercises the crate through its public API only, as the SQL layer uses it.

use sqlparse::ast::{
    AlterAction, ColumnConstraint, ColumnConstraintKind, ColumnDef, CompoundOp, Expr, ExprKind,
    FromItem, FunctionArgs, Ident, IndexedColumn, InsertSource, JoinKind, Limit, LogicalOp,
    OrderByItem, Parameter, QualifiedName, Quantifier, Query, Reference, Select, SelectItem,
    SortOrder, Statement, TableConstraint, TableConstraintKind, TableRef,
};
use sqlparse::{ParseError, Span, parse};

fn query(sql: &str) -> Query {
    match parse(sql) {
        Ok(Statement::Query(query)) => *query,
        Ok(statement) => panic!("`{sql}` is not a query: {statement:?}"),
        Err(error) => panic!("`{sql}` failed to parse: {error}"),
    }
}

/// The single `SELECT` of a query that has no `UNION`. Its `ORDER BY` and
/// `LIMIT` belong to the query, so use [`query`] to look at those.
fn select(sql: &str) -> Select {
    let query = query(sql);
    assert!(query.compounds.is_empty(), "`{sql}` is a compound query");
    query.select
}

fn where_clause(condition: &str) -> (String, Expr) {
    let sql = format!("SELECT * FROM t WHERE {condition}");
    let selection = select(&sql).selection.expect("query has a WHERE clause");
    (sql, selection)
}

/// A name as a shape shows it: as written, or in double quotes, with a
/// quote inside doubled, if it was quoted, so that `"a"` and `a` differ.
fn show(ident: &Ident) -> String {
    if ident.quoted {
        format!("\"{}\"", ident.name.replace('"', "\"\""))
    } else {
        ident.name.to_string()
    }
}

/// Renders the tree shape of an expression, e.g. `(Add 1 (Multiply 2 3))`.
/// A subquery is rendered as its table and `WHERE` clause: `[t (Eq a 1)]`.
fn render(expr: &Expr) -> String {
    let render_all = |exprs: &[Expr], separator: &str| {
        let rendered: Vec<_> = exprs.iter().map(render).collect();
        rendered.join(separator)
    };
    let in_operator = |negated: bool| if negated { "NotIn" } else { "In" };
    match &expr.kind {
        ExprKind::Null => "NULL".to_string(),
        ExprKind::Boolean(true) => "TRUE".to_string(),
        ExprKind::Boolean(false) => "FALSE".to_string(),
        ExprKind::Integer(value) => value.to_string(),
        ExprKind::Decimal(value) => format!("{value:?}"),
        ExprKind::String(value) => format!("'{value}'"),
        ExprKind::Blob(bytes) => {
            let digits: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            format!("x'{digits}'")
        }
        ExprKind::Parameter(Parameter::Positional) => "?".to_string(),
        ExprKind::Parameter(Parameter::Numbered(number)) => format!("?{number}"),
        ExprKind::Parameter(Parameter::Named { prefix, name }) => format!("{prefix}{name}"),
        ExprKind::IsNull {
            expr,
            negated: false,
        } => format!("(IsNull {})", render(expr)),
        ExprKind::IsNull {
            expr,
            negated: true,
        } => format!("(IsNotNull {})", render(expr)),
        ExprKind::IsBoolean {
            expr,
            value,
            negated,
        } => {
            let not = if *negated { "Not" } else { "" };
            let value = if *value { "True" } else { "False" };
            format!("(Is{not}{value} {})", render(expr))
        }
        ExprKind::Like {
            expr,
            pattern,
            escape,
            negated,
        } => {
            let not = if *negated { "Not" } else { "" };
            let escape = match escape {
                Some(escape) => format!(" Escape {}", render(escape)),
                None => String::new(),
            };
            format!("({not}Like {} {}{escape})", render(expr), render(pattern))
        }
        ExprKind::Regexp {
            expr,
            pattern,
            negated,
        } => {
            let not = if *negated { "Not" } else { "" };
            format!("({not}Regexp {} {})", render(expr), render(pattern))
        }
        ExprKind::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let not = if *negated { "Not" } else { "" };
            let (low, high) = (render(low), render(high));
            format!("({not}Between {} {low} {high})", render(expr))
        }
        ExprKind::Collate { expr, collation } => {
            format!("(Collate {} {})", render(expr), show(collation))
        }
        ExprKind::Cast { expr, data_type } => format!("(Cast {} {data_type:?})", render(expr)),
        ExprKind::Column { table: None, name } => show(name),
        ExprKind::Column {
            table: Some(table),
            name,
        } => format!("{}.{}", show(table), show(name)),
        ExprKind::Unary { op, operand } => format!("({op:?} {})", render(operand)),
        ExprKind::Logical { op, operands } => format!("({op:?} {})", render_all(operands, " ")),
        ExprKind::Binary { left, op, right } => {
            format!("({op:?} {} {})", render(left), render(right))
        }
        ExprKind::Function {
            name,
            distinct,
            args,
        } => {
            let distinct = if *distinct { "DISTINCT " } else { "" };
            let args = match args {
                FunctionArgs::Wildcard => "*".to_string(),
                FunctionArgs::List(args) => render_all(args, ", "),
            };
            format!("{}({distinct}{args})", show(name))
        }
        ExprKind::Subquery(subquery) => format!("(Subquery {})", render_subquery(subquery)),
        ExprKind::Row(elements) => format!("(Row {})", render_all(elements, " ")),
        ExprKind::Exists(subquery) => format!("(Exists {})", render_subquery(subquery)),
        ExprKind::InList {
            expr,
            list,
            negated,
        } => {
            let op = in_operator(*negated);
            format!("({op} {} ({}))", render(expr), render_all(list, " "))
        }
        ExprKind::InSubquery {
            expr,
            subquery,
            negated,
        } => {
            let op = in_operator(*negated);
            format!("({op} {} {})", render(expr), render_subquery(subquery))
        }
        ExprKind::Quantified {
            left,
            op,
            quantifier,
            subquery,
        } => format!(
            "({op:?} {quantifier:?} {} {})",
            render(left),
            render_subquery(subquery)
        ),
    }
}

/// Renders a query as the tables and `WHERE` clause of each of its
/// `SELECT`s: `[t (Eq a 1)]`, or `[t] Union [s]` for a compound query.
fn render_subquery(subquery: &Query) -> String {
    let render_select = |select: &Select| {
        let tables: Vec<_> = select.from.iter().map(render_from_item).collect();
        let table = tables.join(", ");
        match &select.selection {
            Some(condition) => format!("[{table} {}]", render(condition)),
            None => format!("[{table}]"),
        }
    };
    let mut rendered = render_select(&subquery.select);
    for compound in &subquery.compounds {
        rendered += &format!(" {:?} {}", compound.op, render_select(&compound.select));
    }
    rendered
}

/// Renders a table reference as `name`, `name AS alias` or, for a subquery,
/// `[...] AS alias`. A qualified name is `schema.name`.
fn render_table(table: &TableRef) -> String {
    match table {
        TableRef::Table { name, alias: None } => show_qualified(name),
        TableRef::Table {
            name,
            alias: Some(alias),
        } => format!("{} AS {}", show_qualified(name), show(alias)),
        TableRef::Subquery { subquery, alias } => {
            format!("{} AS {}", render_subquery(subquery), show(alias))
        }
    }
}

/// Renders one item of a `FROM` clause as its table followed by its joins,
/// e.g. `a AS x Left b ON (Eq x.id b.id) Cross c`.
fn render_from_item(item: &FromItem) -> String {
    let mut rendered = render_table(&item.table);
    for join in &item.joins {
        rendered += &format!(" {:?} {}", join.kind, render_table(&join.table));
        if let Some(on) = &join.on {
            rendered += &format!(" ON {}", render(on));
        }
    }
    rendered
}

/// The single item of a `FROM` clause that has no commas.
fn only_item(select: &Select) -> &FromItem {
    match select.from.as_slice() {
        [item] => item,
        items => panic!("expected one FROM item, got {items:?}"),
    }
}

/// Renders the select list, e.g. `["*", "u.*", "(Add a 1) AS total"]`.
fn render_projection(select: &Select) -> Vec<String> {
    let render_item = |item: &SelectItem| match item {
        SelectItem::Wildcard => "*".to_string(),
        SelectItem::QualifiedWildcard(table) => format!("{}.*", show(table)),
        SelectItem::Expr { expr, alias: None } => render(expr),
        SelectItem::Expr {
            expr,
            alias: Some(alias),
        } => format!("{} AS {}", render(expr), show(alias)),
    };
    select.projection.iter().map(render_item).collect()
}

/// The first operand of an `AND` or `OR` list.
fn first_operand(expr: Expr) -> Expr {
    match expr.kind {
        ExprKind::Logical { mut operands, .. } => operands.swap_remove(0),
        _ => panic!("expected a logical list, got {expr:?}"),
    }
}

/// Renders the tree shape of `condition` parsed as a `WHERE` clause.
fn shape(condition: &str) -> String {
    render(&where_clause(condition).1)
}

fn assert_shapes(cases: &[(&str, &str)]) {
    for &(condition, expected) in cases {
        assert_eq!(shape(condition), expected, "for `{condition}`");
    }
}

fn error(sql: &str) -> ParseError {
    match parse(sql) {
        Ok(statement) => panic!("`{sql}` should not parse, got {statement:?}"),
        Err(error) => error,
    }
}

/// Checks each `(sql, message, span)` case.
fn assert_errors_at(cases: &[(&str, &str, Span)]) {
    for &(sql, message, span) in cases {
        let error = error(sql);
        assert_eq!(
            (error.message.as_str(), error.span),
            (message, span),
            "for `{sql}`"
        );
    }
}

/// Checks each `(sql, message, found)` case, where `found` is the source text
/// the error's span must cover. An empty `found` means end of input. If the
/// text occurs more than once in `sql`, the error must be at the last
/// occurrence; use [`assert_errors_at`] when it is at another.
fn assert_errors(cases: &[(&str, &str, &str)]) {
    for &(sql, message, found) in cases {
        let error = error(sql);
        let covered = &sql[error.span.start..error.span.end];
        assert_eq!(
            (error.message.as_str(), covered),
            (message, found),
            "for `{sql}`"
        );
        // The text alone does not say where the error is when it occurs more
        // than once, so the span must be its last occurrence. For an empty
        // `found` that is the end of the input.
        assert_eq!(
            Some(error.span.start),
            sql.rfind(found),
            "the error is not at the last `{found}` in `{sql}`"
        );
    }
}

/// Like [`assert_errors`], with each `condition` placed in a `WHERE` clause.
fn assert_condition_errors(cases: &[(&str, &str, &str)]) {
    for &(condition, message, found) in cases {
        let sql = format!("SELECT * FROM t WHERE {condition}");
        assert_errors(&[(&sql, message, found)]);
    }
}

/// A qualified name as `schema.name`, or `name` when it has no schema.
fn show_qualified(name: &QualifiedName) -> String {
    match &name.schema {
        Some(schema) => format!("{}.{}", show(schema), show(&name.name)),
        None => show(&name.name),
    }
}

fn show_all(names: &[Ident]) -> String {
    let shown: Vec<_> = names.iter().map(show).collect();
    shown.join(", ")
}

/// `name`, then `Collate c` and `Desc` when they are there. `Asc` is not
/// shown, written or not.
fn render_indexed_columns(columns: &[IndexedColumn]) -> String {
    let render_one = |column: &IndexedColumn| {
        let mut rendered = show(&column.name);
        if let Some(collation) = &column.collation {
            rendered += &format!(" Collate {}", show(collation));
        }
        if column.order == SortOrder::Desc {
            rendered += " Desc";
        }
        rendered
    };
    let rendered: Vec<_> = columns.iter().map(render_one).collect();
    rendered.join(", ")
}

/// `References(t(a, b) OnDelete Cascade OnUpdate SetNull)`.
fn render_reference(reference: &Reference) -> String {
    let mut rendered = show_qualified(&reference.table);
    if !reference.columns.is_empty() {
        rendered += &format!("({})", show_all(&reference.columns));
    }
    if let Some(action) = reference.on_delete {
        rendered += &format!(" OnDelete {action:?}");
    }
    if let Some(action) = reference.on_update {
        rendered += &format!(" OnUpdate {action:?}");
    }
    format!("References({rendered})")
}

/// `name:` for a constraint given a name with `CONSTRAINT name`.
fn constraint_name(name: &Option<Ident>) -> String {
    match name {
        Some(name) => format!("{}:", show(name)),
        None => String::new(),
    }
}

fn render_column_constraint(constraint: &ColumnConstraint) -> String {
    let kind = match &constraint.kind {
        ColumnConstraintKind::NotNull => "NotNull".to_string(),
        ColumnConstraintKind::PrimaryKey => "PrimaryKey".to_string(),
        ColumnConstraintKind::Unique => "Unique".to_string(),
        ColumnConstraintKind::Check(expr) => format!("Check({})", render(expr)),
        ColumnConstraintKind::Default(expr) => format!("Default({})", render(expr)),
        ColumnConstraintKind::Collate(collation) => format!("Collate({})", show(collation)),
        ColumnConstraintKind::References(reference) => render_reference(reference),
    };
    format!("{}{kind}", constraint_name(&constraint.name))
}

/// `name Type constraint ...`, e.g. `a Integer NotNull c:Default(1)`.
fn render_column(column: &ColumnDef) -> String {
    let mut rendered = format!("{} {:?}", show(&column.name), column.data_type);
    for constraint in &column.constraints {
        rendered += " ";
        rendered += &render_column_constraint(constraint);
    }
    rendered
}

fn render_table_constraint(constraint: &TableConstraint) -> String {
    let kind = match &constraint.kind {
        TableConstraintKind::PrimaryKey(columns) => {
            format!("PrimaryKey({})", render_indexed_columns(columns))
        }
        TableConstraintKind::Unique(columns) => {
            format!("Unique({})", render_indexed_columns(columns))
        }
        TableConstraintKind::Check(expr) => format!("Check({})", render(expr)),
        TableConstraintKind::ForeignKey {
            columns,
            references,
        } => format!(
            "ForeignKey({}) {}",
            show_all(columns),
            render_reference(references)
        ),
    };
    format!("{}{kind}", constraint_name(&constraint.name))
}

/// ` OrderBy a Desc, b Limit 1 Offset 2`: the tail of a query or of a write,
/// each part only when it is there. `Asc` is not shown, written or not.
fn render_tail(order_by: &[OrderByItem], limit: &Option<Limit>) -> String {
    let mut rendered = String::new();
    if !order_by.is_empty() {
        let render_item = |item: &OrderByItem| {
            let desc = if item.order == SortOrder::Desc {
                " Desc"
            } else {
                ""
            };
            format!("{}{desc}", render(&item.expr))
        };
        let items: Vec<_> = order_by.iter().map(render_item).collect();
        rendered += &format!(" OrderBy {}", items.join(", "));
    }
    if let Some(limit) = limit {
        rendered += &format!(" Limit {}", render(&limit.count));
        if let Some(offset) = &limit.offset {
            rendered += &format!(" Offset {}", render(offset));
        }
    }
    rendered
}

/// A query that a statement holds: its `SELECT`s as [`render_subquery`]
/// shows them, then its `ORDER BY` and `LIMIT`.
fn render_held_query(query: &Query) -> String {
    let tail = render_tail(&query.order_by, &query.limit);
    format!("{}{tail}", render_subquery(query))
}

/// ` Where (Eq a 1)`, or nothing.
fn render_selection(selection: &Option<Expr>) -> String {
    match selection {
        Some(selection) => format!(" Where {}", render(selection)),
        None => String::new(),
    }
}

/// ` (a, b)`, or nothing for an empty list.
fn render_column_list(columns: &[Ident]) -> String {
    if columns.is_empty() {
        String::new()
    } else {
        format!(" ({})", show_all(columns))
    }
}

/// Renders the tree shape of a statement, e.g.
/// `CreateTable t (a Integer NotNull, b Text | PrimaryKey(a))`, where the
/// table constraints follow the `|`.
fn render_statement(statement: &Statement) -> String {
    fn if_exists(present: bool, words: &'static str) -> &'static str {
        if present { words } else { "" }
    }
    match statement {
        Statement::Query(query) => format!("Query {}", render_subquery(query)),
        Statement::Insert(insert) => {
            let source = match &insert.source {
                InsertSource::Values(rows) => {
                    let render_row = |row: &Vec<Expr>| {
                        let values: Vec<_> = row.iter().map(render).collect();
                        format!("({})", values.join(", "))
                    };
                    let rows: Vec<_> = rows.iter().map(render_row).collect();
                    format!("Values {}", rows.join(", "))
                }
                InsertSource::Query(query) => format!("Query {}", render_held_query(query)),
            };
            format!(
                "Insert {}{} {source}",
                show_qualified(&insert.table),
                render_column_list(&insert.columns)
            )
        }
        Statement::Update(update) => {
            let assignments: Vec<_> = update
                .assignments
                .iter()
                .map(|assignment| {
                    let value = render(&assignment.value);
                    // One column as before; several as a list in parentheses.
                    let columns = match assignment.columns.as_slice() {
                        [column] => show(column),
                        columns => {
                            let names: Vec<_> = columns.iter().map(show).collect();
                            format!("({})", names.join(", "))
                        }
                    };
                    format!("{columns} = {value}")
                })
                .collect();
            format!(
                "Update {} Set {}{}{}",
                show_qualified(&update.table),
                assignments.join(", "),
                render_selection(&update.selection),
                render_tail(&update.order_by, &update.limit)
            )
        }
        Statement::Delete(delete) => format!(
            "Delete {}{}{}",
            show_qualified(&delete.table),
            render_selection(&delete.selection),
            render_tail(&delete.order_by, &delete.limit)
        ),
        Statement::CreateView(create) => format!(
            "CreateView {}{}{} As {}",
            if_exists(create.if_not_exists, "IfNotExists "),
            show_qualified(&create.name),
            render_column_list(&create.columns),
            render_held_query(&create.query)
        ),
        Statement::DropView(drop) => format!(
            "DropView {}{}",
            if_exists(drop.if_exists, "IfExists "),
            show_qualified(&drop.name)
        ),
        Statement::Commit => "Commit".to_string(),
        Statement::Rollback => "Rollback".to_string(),
        Statement::Analyze(None) => "Analyze".to_string(),
        Statement::Analyze(Some(name)) => format!("Analyze {}", show_qualified(name)),
        Statement::Explain {
            estimate,
            statement,
        } => format!(
            "Explain{} {}",
            if *estimate { "Estimate" } else { "" },
            render_statement(statement)
        ),
        Statement::CreateTable(create) => {
            let columns: Vec<_> = create.columns.iter().map(render_column).collect();
            let mut rendered = format!(
                "CreateTable {}{} ({}",
                if_exists(create.if_not_exists, "IfNotExists "),
                show_qualified(&create.name),
                columns.join(", ")
            );
            if !create.constraints.is_empty() {
                let constraints: Vec<_> = create
                    .constraints
                    .iter()
                    .map(render_table_constraint)
                    .collect();
                rendered += &format!(" | {}", constraints.join(", "));
            }
            rendered + ")"
        }
        Statement::DropTable(drop) => format!(
            "DropTable {}{}",
            if_exists(drop.if_exists, "IfExists "),
            show_qualified(&drop.name)
        ),
        Statement::AlterTable(alter) => {
            let action = match &alter.action {
                AlterAction::RenameTable(name) => format!("RenameTable {}", show(name)),
                AlterAction::RenameColumn { from, to } => {
                    format!("RenameColumn {} {}", show(from), show(to))
                }
                AlterAction::AddColumn(column) => format!("AddColumn ({})", render_column(column)),
                AlterAction::DropColumn(name) => format!("DropColumn {}", show(name)),
            };
            format!("AlterTable {} {action}", show_qualified(&alter.name))
        }
        Statement::CreateIndex(create) => {
            let mut rendered = format!(
                "CreateIndex {}{}{} On {} ({})",
                if_exists(create.unique, "Unique "),
                if_exists(create.if_not_exists, "IfNotExists "),
                show_qualified(&create.name),
                show_qualified(&create.table),
                render_indexed_columns(&create.columns)
            );
            if let Some(selection) = &create.selection {
                rendered += &format!(" Where {}", render(selection));
            }
            rendered
        }
        Statement::DropIndex(drop) => format!(
            "DropIndex {}{}",
            if_exists(drop.if_exists, "IfExists "),
            show_qualified(&drop.name)
        ),
    }
}

fn statement(sql: &str) -> Statement {
    match parse(sql) {
        Ok(statement) => statement,
        Err(error) => panic!("`{sql}` failed to parse: {error}"),
    }
}

/// Checks that each `(sql, rendered)` case parses to that shape.
fn assert_statements(cases: &[(&str, &str)]) {
    for &(sql, expected) in cases {
        assert_eq!(render_statement(&statement(sql)), expected, "for `{sql}`");
    }
}

#[test]
fn select_star() {
    let query = query("SELECT * FROM users");
    assert!(query.compounds.is_empty());
    assert!(query.order_by.is_empty());
    assert_eq!(query.limit, None);

    let select = query.select;
    assert_eq!(select.projection, [SelectItem::Wildcard]);
    let name = QualifiedName {
        schema: None,
        name: Ident {
            name: "users".into(),
            quoted: false,
            span: Span::new(14, 19),
        },
    };
    let table = TableRef::Table { name, alias: None };
    let joins = Vec::new();
    assert_eq!(select.from, [FromItem { table, joins }]);
    assert!(!select.distinct);
    assert_eq!(select.selection, None);
    assert!(select.group_by.is_empty());
    assert_eq!(select.having, None);
}

#[test]
fn projection_list() {
    let select = select("SELECT id, price * 2, 'n/a' FROM items");
    assert_eq!(
        render_projection(&select),
        ["id", "(Multiply price 2)", "'n/a'"]
    );
}

#[test]
fn column_aliases() {
    let sql = "SELECT a AS x, b y, c + 1 AS total, count(*) n, d FROM t";
    let select = select(sql);
    assert_eq!(
        render_projection(&select),
        [
            "a AS x",
            "b AS y",
            "(Add c 1) AS total",
            "count(*) AS n",
            "d"
        ]
    );

    let SelectItem::Expr { expr, alias } = &select.projection[2] else {
        panic!("expected an expression, got {:?}", select.projection[2]);
    };
    let alias = alias.as_ref().expect("item has an alias");
    assert_eq!(&sql[expr.span.start..expr.span.end], "c + 1");
    assert_eq!(&sql[alias.span.start..alias.span.end], "total");
}

#[test]
fn column_alias_errors() {
    assert_errors(&[
        (
            "SELECT a AS FROM t",
            "expected a column alias, found `FROM`",
            "FROM",
        ),
        (
            "SELECT a AS 'x' FROM t",
            "expected a column alias, found `'x'`",
            "'x'",
        ),
        ("SELECT a b c FROM t", "expected `FROM`, found `c`", "c"),
        // Only select-list expressions take an alias.
        ("SELECT * x FROM t", "expected `FROM`, found `x`", "x"),
        ("SELECT u.* x FROM u", "expected `FROM`, found `x`", "x"),
        (
            "SELECT * FROM t ORDER BY a b",
            "expected end of input, found `b`",
            "b",
        ),
        (
            "SELECT * FROM t GROUP BY a AS b",
            "expected end of input, found `AS`",
            "AS",
        ),
        (
            "SELECT * FROM t WHERE f(a b)",
            "expected `)`, found `b`",
            "b",
        ),
    ]);
}

#[test]
fn qualified_wildcards() {
    let sql = "SELECT u.*, o.id, * FROM users u JOIN orders o ON o.user_id = u.id";
    let select = select(sql);
    assert_eq!(render_projection(&select), ["u.*", "o.id", "*"]);
    let SelectItem::QualifiedWildcard(table) = &select.projection[0] else {
        panic!("expected a wildcard, got {:?}", select.projection[0]);
    };
    assert_eq!(table.span, Span::new(7, 8));

    // `table.*` is a select item, not an expression.
    assert_errors(&[
        ("SELECT u.* + 1 FROM u", "expected `FROM`, found `+`", "+"),
        (
            "SELECT count(u.*) FROM u",
            "expected a column name, found `*`",
            "*",
        ),
        (
            "SELECT * FROM u WHERE u.*",
            "expected a column name, found `*`",
            "*",
        ),
        (
            "SELECT u. FROM users u",
            "expected a column name, found `FROM`",
            "FROM",
        ),
        (
            "SELECT u.",
            "expected a column name, found end of input",
            "",
        ),
    ]);
}

#[test]
fn select_distinct() {
    let select = select("SELECT DISTINCT a, b FROM t");
    assert!(select.distinct);
    assert_eq!(render_projection(&select), ["a", "b"]);

    assert!(self::select("select distinct * from t").distinct);
    assert!(self::select("SELECT DISTINCT t.* FROM t").distinct);
    assert!(!self::select("SELECT a FROM t").distinct);

    // Each query has its own flag.
    let outer = self::select("SELECT a FROM t WHERE EXISTS (SELECT DISTINCT b FROM s)");
    assert!(!outer.distinct);
    let ExprKind::Exists(subquery) = outer.selection.unwrap().kind else {
        panic!("expected EXISTS in the WHERE clause");
    };
    assert!(subquery.select.distinct);

    assert_errors(&[
        (
            "SELECT DISTINCT FROM t",
            "expected an expression, found `FROM`",
            "FROM",
        ),
        (
            "SELECT a, DISTINCT b FROM t",
            "expected an expression, found `DISTINCT`",
            "DISTINCT",
        ),
        (
            "SELECT DISTINCT DISTINCT a FROM t",
            "expected an expression, found `DISTINCT`",
            "DISTINCT",
        ),
        (
            "SELECT DISTINCT ON (a) b FROM t",
            "expected an expression, found `ON`",
            "ON",
        ),
        (
            "SELECT * FROM t ORDER BY DISTINCT a",
            "expected an expression, found `DISTINCT`",
            "DISTINCT",
        ),
        (
            "SELECT * FROM distinct",
            "expected a table name, found `distinct`",
            "distinct",
        ),
    ]);
}

#[test]
fn keywords_are_case_insensitive() {
    assert_eq!(
        select("select * from t where a = 1 and not b = 2 order by a desc").selection,
        select("SELECT * FROM t WHERE a = 1 AND NOT b = 2 ORDER BY a DESC").selection,
    );
}

#[test]
fn keywords_are_reserved() {
    assert_errors(&[
        (
            "SELECT order FROM t",
            "expected an expression, found `order`",
            "order",
        ),
        (
            "SELECT * FROM cross",
            "expected a table name, found `cross`",
            "cross",
        ),
        (
            "SELECT * FROM null",
            "expected a table name, found `null`",
            "null",
        ),
        (
            "SELECT a AS true FROM t",
            "expected a column alias, found `true`",
            "true",
        ),
        ("SELECT cast FROM t", "expected `(`, found `FROM`", "FROM"),
        (
            "SELECT is FROM t",
            "expected an expression, found `is`",
            "is",
        ),
        // Which also rules them out as function names.
        (
            "SELECT left(name, 1) FROM t",
            "expected an expression, found `left`",
            "left",
        ),
    ]);
}

/// A quoted identifier can stand wherever a name can.
#[test]
fn quoted_identifiers() {
    let select = select(
        "SELECT \"my col\", \"t 1\".\"a\" AS \"x y\", t.\"b\" \"z\", \"t 1\".*, \"f\"(1) \
         FROM \"my table\" AS \"t 1\" JOIN \"o\"\"k\" \"q\" ON \"q\".id = 1, \
         (SELECT * FROM s) \"sub\" \
         WHERE \"a\" = \"b\" COLLATE \"my collation\"",
    );
    assert_eq!(
        render_projection(&select),
        [
            "\"my col\"",
            "\"t 1\".\"a\" AS \"x y\"",
            "t.\"b\" AS \"z\"",
            "\"t 1\".*",
            "\"f\"(1)"
        ]
    );
    let from: Vec<_> = select.from.iter().map(render_from_item).collect();
    assert_eq!(
        from,
        [
            "\"my table\" AS \"t 1\" Inner \"o\"\"k\" AS \"q\" ON (Eq \"q\".id 1)",
            "[s] AS \"sub\""
        ]
    );
    assert_eq!(
        render(select.selection.as_ref().unwrap()),
        "(Eq \"a\" (Collate \"b\" \"my collation\"))"
    );
    assert_shapes(&[
        ("\"a\" IN (\"b\", c)", "(In \"a\" (\"b\" c))"),
        ("\"t\" . \"a\" = 1", "(Eq \"t\".\"a\" 1)"),
        ("\"count\"(*) > 1", "(Gt \"count\"(*) 1)"),
        ("a COLLATE \"nocase\"", "(Collate a \"nocase\")"),
    ]);

    // The name, the flag and the span of one, read from the tree.
    let sql = "SELECT * FROM t WHERE \"a\"\"b\" = 1";
    let (_, condition) = where_clause("\"a\"\"b\" = 1");
    let ExprKind::Binary { left, .. } = condition.kind else {
        panic!("expected a comparison, got {condition:?}");
    };
    let ExprKind::Column { table: None, name } = left.kind else {
        panic!("expected a column, got {left:?}");
    };
    assert_eq!((&*name.name, name.quoted), ("a\"b", true));
    assert_eq!(&sql[name.span.start..name.span.end], "\"a\"\"b\"");

    // The same name quoted and unquoted is different source.
    let ident = |quoted| Ident {
        name: "a".into(),
        quoted,
        span: Span::new(0, 1),
    };
    assert_ne!(ident(true), ident(false));
    let (_, unquoted) = where_clause("a");
    let (_, quoted) = where_clause("\"a\"");
    let names = [&unquoted, &quoted].map(|expr| match &expr.kind {
        ExprKind::Column { name, .. } => (name.name.clone(), name.quoted),
        _ => panic!("expected a column, got {expr:?}"),
    });
    assert_eq!(names, [("a".into(), false), ("a".into(), true)]);
}

/// A quoted word is a name, never a keyword, so quoting is the way to use a
/// reserved word as a name.
#[test]
fn quoted_words_are_names() {
    for keyword in [
        "order", "cross", "null", "true", "cast", "is", "left", "SELECT",
    ] {
        let sql = format!("SELECT \"{keyword}\" AS \"{keyword}\" FROM \"{keyword}\" \"{keyword}\"");
        let select = select(&sql);
        let quoted = format!("\"{keyword}\"");
        assert_eq!(
            render_projection(&select),
            [format!("{quoted} AS {quoted}")]
        );
        assert_eq!(
            render_from_item(only_item(&select)),
            format!("{quoted} AS {quoted}")
        );
    }
    assert_shapes(&[
        ("\"left\"(name, 1) = 'a'", "(Eq \"left\"(name, 1) 'a')"),
        ("\"cast\"(a)", "\"cast\"(a)"),
        ("\"exists\"(a)", "\"exists\"(a)"),
        // Columns, not literals.
        ("\"true\" AND \"null\"", "(And \"true\" \"null\")"),
        // A double-quoted word is a name, never a string.
        ("a = \"abc\"", "(Eq a \"abc\")"),
    ]);
    let (_, comparison) = where_clause("a = \"abc\"");
    let ExprKind::Binary { right, .. } = comparison.kind else {
        panic!("expected a comparison, got {comparison:?}");
    };
    assert!(matches!(right.kind, ExprKind::Column { .. }));
}

#[test]
fn quoted_identifier_errors() {
    let types = "expected `INTEGER`, `REAL`, `TEXT`, `BLOB` or `BOOLEAN`";
    assert_errors_at(&[
        (
            "SELECT * FROM t WHERE \"abc",
            "unterminated quoted identifier",
            Span::new(22, 26),
        ),
        (
            "SELECT \"a FROM t WHERE b = 1",
            "unterminated quoted identifier",
            Span::new(7, 28),
        ),
        // Inside the quotes, only a quote ends it: not a string, not a comment.
        (
            "SELECT \"a -- 'b' FROM t",
            "unterminated quoted identifier",
            Span::new(7, 23),
        ),
        (
            "SELECT \"\" FROM t",
            "quoted identifier is empty",
            Span::new(7, 9),
        ),
        (
            "SELECT `a` FROM t",
            "unexpected character ```",
            Span::new(7, 8),
        ),
        (
            "SELECT [a] FROM t",
            "unexpected character `[`",
            Span::new(7, 8),
        ),
    ]);
    assert_errors(&[
        (
            "SELECT \"a\" AS \"\" FROM t",
            "quoted identifier is empty",
            "\"\"",
        ),
        (
            "SELECT CAST(a AS \"INTEGER\") FROM t",
            &format!("{types}, found `\"INTEGER\"`"),
            "\"INTEGER\"",
        ),
        (
            "SELECT * FROM t LIMIT 1 \"offset\" 2",
            "expected end of input, found `\"offset\"`",
            "\"offset\"",
        ),
        (
            "SELECT * FROM t WHERE a IS \"null\"",
            "expected `NULL`, `TRUE` or `FALSE`, found `\"null\"`",
            "\"null\"",
        ),
        // No schema-qualified names.
        (
            "SELECT \"a\".\"b\".\"c\" FROM t",
            "expected `FROM`, found `.`",
            ".",
        ),
        (
            "SELECT \"a\" \"b\" \"c\" FROM t",
            "expected `FROM`, found `\"c\"`",
            "\"c\"",
        ),
        // A string is never a name.
        ("SELECT a 'x' FROM t", "expected `FROM`, found `'x'`", "'x'"),
        (
            "SELECT \"x\"'01' FROM t",
            "expected `FROM`, found `'01'`",
            "'01'",
        ),
        (
            "SELECT * FROM t WHERE a = :\"a\"",
            "expected a parameter name after `:`",
            ":",
        ),
    ]);
}

#[test]
fn trailing_semicolon_is_optional() {
    assert_eq!(select("SELECT * FROM t;"), select("SELECT * FROM t"));
}

#[test]
fn doubled_quote_escapes_a_quote() {
    assert_eq!(shape("name = 'it''s'"), "(Eq name 'it's')");
}

#[test]
fn operator_precedence() {
    assert_shapes(&[
        ("1 + 2 * 3", "(Add 1 (Multiply 2 3))"),
        ("1 * 2 + 3", "(Add (Multiply 1 2) 3)"),
        ("a + 1 < b - 2", "(Lt (Add a 1) (Subtract b 2))"),
        (
            "a = 1 OR b = 2 AND c = 3",
            "(Or (Eq a 1) (And (Eq b 2) (Eq c 3)))",
        ),
        ("NOT a = 1 AND b = 2", "(And (Not (Eq a 1)) (Eq b 2))"),
        ("NOT NOT a", "(Not (Not a))"),
        ("-a * b", "(Multiply (Negate a) b)"),
        ("a - -b", "(Subtract a (Negate b))"),
        ("(1 + 2) * 3", "(Multiply (Add 1 2) 3)"),
        ("a <> 1 AND b != 2", "(And (NotEq a 1) (NotEq b 2))"),
        ("a <= 1 OR b >= 2", "(Or (LtEq a 1) (GtEq b 2))"),
        ("u.id = o.user_id + 1", "(Eq u.id (Add o.user_id 1))"),
    ]);
}

/// As in SQLite, `<`, `<=`, `>` and `>=` bind tighter than `=` and `<>`.
#[test]
fn inequalities_bind_tighter_than_equality() {
    assert_shapes(&[
        ("a = b < c", "(Eq a (Lt b c))"),
        ("a < b = c", "(Eq (Lt a b) c)"),
        ("a <> b >= c", "(NotEq a (GtEq b c))"),
        ("a <= b != c > d", "(NotEq (LtEq a b) (Gt c d))"),
        ("a = b + 1 < c * 2", "(Eq a (Lt (Add b 1) (Multiply c 2)))"),
        ("NOT a = b < c", "(Not (Eq a (Lt b c)))"),
        // Each level still groups from the left.
        ("a < b < c", "(Lt (Lt a b) c)"),
        ("a = b = c", "(Eq (Eq a b) c)"),
        ("a = b <> c", "(NotEq (Eq a b) c)"),
        // IN, IS, LIKE and BETWEEN are on the level of `=`.
        ("a < b IN (1, 2)", "(In (Lt a b) (1 2))"),
        ("a IN (1, 2) < b", "(Lt (In a (1 2)) b)"),
        ("a = b IN (1, 2)", "(In (Eq a b) (1 2))"),
        ("a < b IS NULL", "(IsNull (Lt a b))"),
    ]);
}

#[test]
fn like_and_regexp() {
    assert_shapes(&[
        ("a LIKE 'x%'", "(Like a 'x%')"),
        ("a NOT LIKE b", "(NotLike a b)"),
        ("a like b escape '!'", "(Like a b Escape '!')"),
        ("a not like b ESCAPE c", "(NotLike a b Escape c)"),
        ("a REGEXP '^x'", "(Regexp a '^x')"),
        ("a NOT REGEXP b", "(NotRegexp a b)"),
        // The pattern and the escape take operators tighter than `=`.
        ("a LIKE b < c", "(Like a (Lt b c))"),
        ("a LIKE b + 'x'", "(Like a (Add b 'x'))"),
        ("a LIKE b ESCAPE c < d", "(Like a b Escape (Lt c d))"),
        ("a REGEXP b < c", "(Regexp a (Lt b c))"),
        // An operator on the level of `=` applies to the whole test.
        ("a LIKE b = c", "(Eq (Like a b) c)"),
        ("a LIKE b ESCAPE c = d", "(Eq (Like a b Escape c) d)"),
        ("a LIKE b LIKE c", "(Like (Like a b) c)"),
        ("a LIKE b IS NULL", "(IsNull (Like a b))"),
        ("a = b LIKE c", "(Like (Eq a b) c)"),
        ("a < b LIKE c", "(Like (Lt a b) c)"),
        ("a + 1 LIKE b", "(Like (Add a 1) b)"),
        ("NOT a LIKE b", "(Not (Like a b))"),
        ("a LIKE b AND c REGEXP d", "(And (Like a b) (Regexp c d))"),
        ("lower(a) LIKE lower(b)", "(Like lower(a) lower(b))"),
    ]);

    let (sql, conjunction) = where_clause("t.a not like 'x' escape '!' AND b");
    let like = first_operand(conjunction);
    assert_eq!(
        &sql[like.span.start..like.span.end],
        "t.a not like 'x' escape '!'"
    );

    assert_condition_errors(&[
        ("a LIKE", "expected an expression, found end of input", ""),
        (
            "a NOT LIKE",
            "expected an expression, found end of input",
            "",
        ),
        (
            "a LIKE b ESCAPE",
            "expected an expression, found end of input",
            "",
        ),
        ("LIKE b", "expected an expression, found `LIKE`", "LIKE"),
        (
            "a LIKE LIKE b",
            "expected an expression, found `LIKE`",
            "LIKE",
        ),
        (
            "a LIKE b ESCAPE c ESCAPE d",
            "expected end of input, found `ESCAPE`",
            "ESCAPE",
        ),
        // ESCAPE belongs to LIKE only.
        (
            "a REGEXP b ESCAPE c",
            "expected end of input, found `ESCAPE`",
            "ESCAPE",
        ),
        (
            "a = b ESCAPE c",
            "expected end of input, found `ESCAPE`",
            "ESCAPE",
        ),
    ]);
}

#[test]
fn between() {
    assert_shapes(&[
        ("a BETWEEN 1 AND 10", "(Between a 1 10)"),
        ("a NOT BETWEEN b AND c", "(NotBetween a b c)"),
        ("a between 1 and 10", "(Between a 1 10)"),
        // The AND of a BETWEEN is not a logical AND.
        ("a BETWEEN 1 AND 10 AND b", "(And (Between a 1 10) b)"),
        (
            "a BETWEEN 1 AND 10 OR b BETWEEN 2 AND 3",
            "(Or (Between a 1 10) (Between b 2 3))",
        ),
        ("x AND a BETWEEN 1 AND 2 AND y", "(And x (Between a 1 2) y)"),
        // The low bound runs up to that AND, so it takes anything tighter.
        (
            "a BETWEEN b + 1 AND c * 2",
            "(Between a (Add b 1) (Multiply c 2))",
        ),
        ("a BETWEEN b = c AND d", "(Between a (Eq b c) d)"),
        ("a BETWEEN b < c AND d", "(Between a (Lt b c) d)"),
        ("a BETWEEN NOT b AND c", "(Between a (Not b) c)"),
        (
            "a BETWEEN b BETWEEN 1 AND 4 AND 9",
            "(Between a (Between b 1 4) 9)",
        ),
        // The high bound takes only operators tighter than `=`.
        ("a BETWEEN 1 AND 2 < 3", "(Between a 1 (Lt 2 3))"),
        ("a BETWEEN 1 AND 9 = b", "(Eq (Between a 1 9) b)"),
        ("a BETWEEN 1 AND 9 IS NULL", "(IsNull (Between a 1 9))"),
        (
            "a BETWEEN 1 AND 2 BETWEEN 3 AND 4",
            "(Between (Between a 1 2) 3 4)",
        ),
        ("NOT a BETWEEN 1 AND 2", "(Not (Between a 1 2))"),
        ("a = b BETWEEN 1 AND 2", "(Between (Eq a b) 1 2)"),
        ("a + 1 BETWEEN 1 AND 2", "(Between (Add a 1) 1 2)"),
        (
            "-a BETWEEN -3 AND -1",
            "(Between (Negate a) (Negate 3) (Negate 1))",
        ),
    ]);

    let (sql, conjunction) = where_clause("t.a not between 1 and b + 2 AND c");
    let between = first_operand(conjunction);
    assert_eq!(
        &sql[between.span.start..between.span.end],
        "t.a not between 1 and b + 2"
    );

    assert_condition_errors(&[
        ("a BETWEEN 1", "expected `AND`, found end of input", ""),
        ("a BETWEEN 1, 2", "expected `AND`, found `,`", ","),
        ("a BETWEEN 1 OR 2 AND 3", "expected `AND`, found `OR`", "OR"),
        (
            "a BETWEEN AND 3",
            "expected an expression, found `AND`",
            "AND",
        ),
        (
            "a BETWEEN 1 AND",
            "expected an expression, found end of input",
            "",
        ),
        (
            "a BETWEEN",
            "expected an expression, found end of input",
            "",
        ),
        (
            "BETWEEN 1 AND 2",
            "expected an expression, found `BETWEEN`",
            "BETWEEN",
        ),
    ]);
}

#[test]
fn collate() {
    assert_shapes(&[
        ("a COLLATE nocase = 'x'", "(Eq (Collate a nocase) 'x')"),
        ("a = b COLLATE nocase", "(Eq a (Collate b nocase))"),
        ("a collate NOCASE", "(Collate a NOCASE)"),
        // It binds tighter than every binary operator, but not unary minus.
        ("a * b COLLATE nocase", "(Multiply a (Collate b nocase))"),
        ("a + b COLLATE nocase", "(Add a (Collate b nocase))"),
        ("-a COLLATE nocase", "(Collate (Negate a) nocase)"),
        ("NOT a COLLATE nocase", "(Not (Collate a nocase))"),
        ("(a + b) COLLATE nocase", "(Collate (Add a b) nocase)"),
        ("a COLLATE x COLLATE y", "(Collate (Collate a x) y)"),
        ("a LIKE b COLLATE nocase", "(Like a (Collate b nocase))"),
        ("a COLLATE nocase IN ('x')", "(In (Collate a nocase) ('x'))"),
        ("f(a) COLLATE binary", "(Collate f(a) binary)"),
        ("a COLLATE nocase IS NULL", "(IsNull (Collate a nocase))"),
        ("a COLLATE \"nocase\"", "(Collate a \"nocase\")"),
        ("a COLLATE \"my collation\"", "(Collate a \"my collation\")"),
    ]);

    let sql = "SELECT a COLLATE nocase AS key FROM t ORDER BY a COLLATE nocase DESC, b";
    let query = query(sql);
    assert_eq!(
        render_projection(&query.select),
        ["(Collate a nocase) AS key"]
    );
    assert_eq!(
        describe_order_by(&query),
        [
            ("(Collate a nocase)".to_string(), SortOrder::Desc),
            ("b".to_string(), SortOrder::Asc),
        ]
    );
    let collated = &query.order_by[0].expr;
    assert_eq!(
        &sql[collated.span.start..collated.span.end],
        "a COLLATE nocase"
    );
    let ExprKind::Collate { collation, .. } = &collated.kind else {
        panic!("expected a collation, got {collated:?}");
    };
    assert_eq!(&sql[collation.span.start..collation.span.end], "nocase");

    assert_condition_errors(&[
        (
            "a COLLATE",
            "expected a collation name, found end of input",
            "",
        ),
        (
            "a COLLATE 'nocase'",
            "expected a collation name, found `'nocase'`",
            "'nocase'",
        ),
        ("a COLLATE 1", "expected a collation name, found `1`", "1"),
        (
            "a COLLATE (nocase)",
            "expected a collation name, found `(`",
            "(",
        ),
        (
            "COLLATE nocase",
            "expected an expression, found `COLLATE`",
            "COLLATE",
        ),
    ]);
}

#[test]
fn empty_in_list() {
    assert_shapes(&[
        ("a IN ()", "(In a ())"),
        ("a NOT IN ()", "(NotIn a ())"),
        ("a IN ( ) AND b", "(And (In a ()) b)"),
    ]);
    let (sql, empty) = where_clause("a IN ()");
    assert_eq!(&sql[empty.span.start..empty.span.end], "a IN ()");
    let ExprKind::InList { list, .. } = empty.kind else {
        panic!("expected an IN list, got {empty:?}");
    };
    assert!(list.is_empty());
}

/// Renders the LIMIT clause as its count and optional offset.
fn describe_limit(query: &Query) -> Option<(String, Option<String>)> {
    let limit = query.limit.as_ref()?;
    Some((render(&limit.count), limit.offset.as_ref().map(render)))
}

#[test]
fn limit_and_offset() {
    let rendered =
        |count: &str, offset: Option<&str>| Some((count.to_string(), offset.map(str::to_string)));

    assert_eq!(describe_limit(&query("SELECT * FROM t")), None);
    assert_eq!(
        describe_limit(&query("SELECT * FROM t LIMIT 10")),
        rendered("10", None)
    );
    assert_eq!(
        describe_limit(&query("SELECT * FROM t ORDER BY a LIMIT 10 OFFSET 20;")),
        rendered("10", Some("20"))
    );
    assert_eq!(
        describe_limit(&query("select * from t limit 5 offset 1")),
        rendered("5", Some("1"))
    );
    assert_eq!(
        describe_limit(&query("SELECT * FROM t LIMIT n + 1 OFFSET (p - 1) * n")),
        rendered("(Add n 1)", Some("(Multiply (Subtract p 1) n)"))
    );

    // OFFSET is not reserved: `offset` is still an ordinary name.
    let named = query(
        "SELECT offset, t.offset AS offset FROM t WHERE offset > 1 \
         ORDER BY offset LIMIT offset OFFSET offset",
    );
    assert_eq!(
        render_projection(&named.select),
        ["offset", "t.offset AS offset"]
    );
    assert_eq!(describe_limit(&named), rendered("offset", Some("offset")));
    // Quoted, it is a column: a limit, but never the word `OFFSET`.
    assert_eq!(
        describe_limit(&query("SELECT * FROM t LIMIT \"offset\" OFFSET \"offset\"")),
        rendered("\"offset\"", Some("\"offset\""))
    );

    // Each query has its own.
    let outer = query("SELECT * FROM (SELECT * FROM t ORDER BY a LIMIT 5 OFFSET 2) x LIMIT 1");
    assert_eq!(describe_limit(&outer), rendered("1", None));
    let TableRef::Subquery { subquery, .. } = &only_item(&outer.select).table else {
        panic!("expected a subquery in FROM");
    };
    assert_eq!(describe_limit(subquery), rendered("5", Some("2")));
}

#[test]
fn limit_errors() {
    assert_errors(&[
        (
            "SELECT * FROM t LIMIT",
            "expected an expression, found end of input",
            "",
        ),
        (
            "SELECT * FROM t LIMIT 10 OFFSET",
            "expected an expression, found end of input",
            "",
        ),
        // SQLite's `LIMIT offset, count` form is not supported.
        (
            "SELECT * FROM t LIMIT 1, 2",
            "expected end of input, found `,`",
            ",",
        ),
        // LIMIT comes last, once, and OFFSET only after it.
        (
            "SELECT * FROM t LIMIT 1 ORDER BY a",
            "expected end of input, found `ORDER`",
            "ORDER",
        ),
        (
            "SELECT * FROM t LIMIT 1 LIMIT 2",
            "expected end of input, found `LIMIT`",
            "LIMIT",
        ),
        (
            "SELECT * FROM t LIMIT 1 OFFSET 2 OFFSET 3",
            "expected end of input, found `OFFSET`",
            "OFFSET",
        ),
        // Without LIMIT, the unreserved word OFFSET is read as a table alias.
        (
            "SELECT * FROM t OFFSET 5",
            "expected end of input, found `5`",
            "5",
        ),
        (
            "SELECT * FROM limit",
            "expected a table name, found `limit`",
            "limit",
        ),
        (
            "SELECT * FROM t LIMIT 1 \"OFFSET\" 2",
            "expected end of input, found `\"OFFSET\"`",
            "\"OFFSET\"",
        ),
    ]);
}

#[test]
fn binary_operators_are_left_associative() {
    assert_shapes(&[
        ("1 - 2 - 3", "(Subtract (Subtract 1 2) 3)"),
        ("8 / 4 / 2", "(Divide (Divide 8 4) 2)"),
    ]);
}

#[test]
fn literals() {
    assert_shapes(&[
        ("a = NULL", "(Eq a NULL)"),
        ("NOT TRUE OR false", "(Or (Not TRUE) FALSE)"),
        ("t.a = 1.5", "(Eq t.a 1.5)"),
        ("x = 1.5 + 2", "(Eq x (Add 1.5 2))"),
        ("-0.25 * a", "(Multiply (Negate 0.25) a)"),
        (
            "a IN (NULL, 1.5, 'x', True, 2)",
            "(In a (NULL 1.5 'x' TRUE 2))",
        ),
        ("coalesce(a, null) = 2.0", "(Eq coalesce(a, NULL) 2.0)"),
        // An exponent makes a REAL, and a sign before it is a negation.
        ("a = 1e3", "(Eq a 1000.0)"),
        ("-1e3 * a", "(Multiply (Negate 1000.0) a)"),
        ("1e3 - 1", "(Subtract 1000.0 1)"),
    ]);

    // A decimal is the nearest f64 to what was written.
    let cases = [
        ("1.5", 1.5),
        ("0.1", 0.1),
        ("007.2500", 7.25),
        ("0.0", 0.0),
        ("123456789.125", 123456789.125),
        ("1e3", 1000.0),
        ("1.5e-3", 0.0015),
        ("1E+2", 100.0),
        ("2.5e0", 2.5),
        ("1.7976931348623157e308", f64::MAX),
        ("5e-324", 5e-324),
        ("1e-400", 0.0),
    ];
    for (text, value) in cases {
        let (sql, decimal) = where_clause(text);
        assert_eq!(decimal.kind, ExprKind::Decimal(value), "for `{text}`");
        assert_eq!(&sql[decimal.span.start..decimal.span.end], text);
    }

    let (sql, null) = where_clause("a = null");
    let ExprKind::Binary { right: null, .. } = null.kind else {
        panic!("expected a comparison, got {null:?}");
    };
    assert_eq!(null.kind, ExprKind::Null);
    assert_eq!(&sql[null.span.start..null.span.end], "null");
}

#[test]
fn is_null() {
    assert_shapes(&[
        ("a IS NULL", "(IsNull a)"),
        ("a IS NOT NULL", "(IsNotNull a)"),
        ("a is not null AND b", "(And (IsNotNull a) b)"),
        (
            "a IS NULL OR b IS NOT NULL",
            "(Or (IsNull a) (IsNotNull b))",
        ),
        ("NOT a IS NULL", "(Not (IsNull a))"),
        ("a + 1 IS NULL", "(IsNull (Add a 1))"),
        ("-a IS NULL", "(IsNull (Negate a))"),
        // It sits with the comparisons, which group from the left.
        ("a = b IS NULL", "(IsNull (Eq a b))"),
        ("a IS NULL = b", "(Eq (IsNull a) b)"),
        ("a IN (1, 2) IS NULL", "(IsNull (In a (1 2)))"),
        ("a IS NULL IN (TRUE)", "(In (IsNull a) (TRUE))"),
        ("a IS NULL IS NOT NULL", "(IsNotNull (IsNull a))"),
        ("NULL IS NULL", "(IsNull NULL)"),
        ("CAST(a AS TEXT) IS NULL", "(IsNull (Cast a Text))"),
        ("(SELECT max(b) FROM s) IS NULL", "(IsNull (Subquery [s]))"),
        ("f(a IS NULL, b)", "f((IsNull a), b)"),
    ]);

    let (sql, conjunction) = where_clause("t.a is not null AND b");
    let test = first_operand(conjunction);
    assert_eq!(&sql[test.span.start..test.span.end], "t.a is not null");

    let select = select("SELECT a IS NULL AS missing FROM t JOIN s ON s.x IS NOT NULL");
    assert_eq!(render_projection(&select), ["(IsNull a) AS missing"]);
    assert_eq!(
        render_from_item(only_item(&select)),
        "t Inner s ON (IsNotNull s.x)"
    );
}

/// `ISNULL` and `NOTNULL` are SQLite's postfix spellings of `IS NULL` and
/// `IS NOT NULL`. They sit on the level of `=`.
#[test]
fn isnull_and_notnull() {
    assert_shapes(&[
        ("a ISNULL", "(IsNull a)"),
        ("a NOTNULL", "(IsNotNull a)"),
        ("a isnull OR b NotNull", "(Or (IsNull a) (IsNotNull b))"),
        ("NOT a ISNULL", "(Not (IsNull a))"),
        ("a + 1 NOTNULL", "(IsNotNull (Add a 1))"),
        ("-a ISNULL", "(IsNull (Negate a))"),
        ("a = 1 ISNULL", "(IsNull (Eq a 1))"),
        ("a ISNULL = b", "(Eq (IsNull a) b)"),
        ("1 < a ISNULL", "(IsNull (Lt 1 a))"),
        ("a ISNULL < 1", "(Lt (IsNull a) 1)"),
        ("a LIKE b ISNULL", "(IsNull (Like a b))"),
        ("a BETWEEN 1 AND 2 NOTNULL", "(IsNotNull (Between a 1 2))"),
        ("a IN (1) ISNULL", "(IsNull (In a (1)))"),
        ("a ISNULL IN (1)", "(In (IsNull a) (1))"),
        ("a COLLATE nocase ISNULL", "(IsNull (Collate a nocase))"),
        ("a ISNULL ISNULL", "(IsNull (IsNull a))"),
        ("a NOTNULL NOTNULL", "(IsNotNull (IsNotNull a))"),
        ("a IS NULL ISNULL", "(IsNull (IsNull a))"),
        ("a ISNULL IS NOT TRUE", "(IsNotTrue (IsNull a))"),
        ("f(a ISNULL, b)", "f((IsNull a), b)"),
    ]);

    let (sql, conjunction) = where_clause("t.a notnull AND b");
    let test = first_operand(conjunction);
    assert_eq!(&sql[test.span.start..test.span.end], "t.a notnull");

    // Neither is an alias: both words are reserved.
    let select = select("SELECT a ISNULL, b NOTNULL n FROM t");
    assert_eq!(
        render_projection(&select),
        ["(IsNull a)", "(IsNotNull b) AS n"]
    );

    assert_errors(&[
        (
            "SELECT isnull FROM t",
            "expected an expression, found `isnull`",
            "isnull",
        ),
        (
            "SELECT a AS notnull FROM t",
            "expected a column alias, found `notnull`",
            "notnull",
        ),
        (
            "SELECT a FROM t isnull",
            "expected end of input, found `isnull`",
            "isnull",
        ),
    ]);
    assert_condition_errors(&[
        ("ISNULL", "expected an expression, found `ISNULL`", "ISNULL"),
        (
            "a NOT ISNULL",
            "expected `IN`, `LIKE`, `REGEXP` or `BETWEEN`, found `ISNULL`",
            "ISNULL",
        ),
        ("a ISNULL b", "expected end of input, found `b`", "b"),
    ]);
}

/// `-9223372036854775808` is the smallest `i64`. Its digits alone are out of
/// range, so the minus sign and the digits make one literal.
#[test]
fn the_smallest_integer() {
    assert_shapes(&[
        ("9223372036854775807", "9223372036854775807"),
        ("-9223372036854775807", "(Negate 9223372036854775807)"),
        ("-9223372036854775808", "-9223372036854775808"),
        ("- 9223372036854775808", "-9223372036854775808"),
        ("-09223372036854775808", "-9223372036854775808"),
        (
            "a - -9223372036854775808",
            "(Subtract a -9223372036854775808)",
        ),
        ("- -9223372036854775808", "(Negate -9223372036854775808)"),
        ("-9223372036854775808 + 1", "(Add -9223372036854775808 1)"),
        (
            "-9223372036854775808 COLLATE x",
            "(Collate -9223372036854775808 x)",
        ),
        ("NOT -9223372036854775808", "(Not -9223372036854775808)"),
    ]);

    let (sql, sum) = where_clause("1 + - 9223372036854775808");
    let ExprKind::Binary { right, .. } = sum.kind else {
        panic!("expected a binary operator");
    };
    assert_eq!(right.kind, ExprKind::Integer(i64::MIN));
    assert_eq!(
        &sql[right.span.start..right.span.end],
        "- 9223372036854775808"
    );

    // Without a minus sign directly before them the digits are out of range.
    let message = "integer literal `9223372036854775808` is out of range";
    for condition in [
        "9223372036854775808",
        "a - 9223372036854775808",
        "-(9223372036854775808)",
        "NOT 9223372036854775808",
    ] {
        assert_condition_errors(&[(condition, message, "9223372036854775808")]);
    }
    assert_condition_errors(&[(
        "-9223372036854775809",
        "integer literal `9223372036854775809` is out of range",
        "9223372036854775809",
    )]);
    assert_errors(&[(
        "SELECT a FROM t LIMIT 1 OFFSET 9223372036854775808",
        message,
        "9223372036854775808",
    )]);
}

#[test]
fn comments_are_skipped() {
    // What used to parse as `a > 0 - (-positive)`.
    assert_shapes(&[
        ("a > 0 --positive\nAND b = 1", "(And (Gt a 0) (Eq b 1))"),
        ("a > 0 /* positive */ AND b = 1", "(And (Gt a 0) (Eq b 1))"),
        ("a - -b", "(Subtract a (Negate b))"),
        ("a -/**/- b", "(Subtract a (Negate b))"),
        ("a --b\n- b", "(Subtract a b)"),
        ("a /* / 2 */ * 3", "(Multiply a 3)"),
        ("a = '--' OR a = '/* */'", "(Or (Eq a '--') (Eq a '/* */'))"),
    ]);

    let commented = "-- every user\n\
        SELECT a, --b,\n\
        c /* not d */ FROM /* the table */ t -- no filter\n\
        ORDER BY a; -- done";
    let parsed = query(commented);
    assert_eq!(render_projection(&parsed.select), ["a", "c"]);
    assert_eq!(render_subquery(&parsed), "[t]");
    assert_eq!(
        describe_order_by(&parsed),
        [("a".to_string(), SortOrder::Asc)]
    );

    // A block comment left open runs to the end of the input.
    assert_eq!(shape("a = 1 /* and so on"), "(Eq a 1)");
    assert_eq!(shape("a = 1 /* AND b = 2"), "(Eq a 1)");

    // Spans are still offsets into the commented text.
    let (sql, sum) = where_clause("/* é */ a /* plus */ + b -- end");
    assert_eq!(&sql[sum.span.start..sum.span.end], "a /* plus */ + b");

    assert_errors(&[
        ("-- nothing", "expected a statement, found end of input", ""),
        (
            "/* nothing */",
            "expected a statement, found end of input",
            "",
        ),
        (
            "SELECT a FROM t WHERE a = -- 1",
            "expected an expression, found end of input",
            "",
        ),
        (
            "SELECT a FROM t /* x */ */",
            "expected end of input, found `*`",
            "*",
        ),
        (
            "SELECT a FROM t - 1",
            "expected end of input, found `-`",
            "-",
        ),
    ]);
}

#[test]
fn is_true_and_is_false() {
    assert_shapes(&[
        ("a IS TRUE", "(IsTrue a)"),
        ("a IS NOT TRUE", "(IsNotTrue a)"),
        ("a IS FALSE", "(IsFalse a)"),
        ("a is not false", "(IsNotFalse a)"),
        ("a IS TRUE AND b", "(And (IsTrue a) b)"),
        (
            "a IS TRUE OR b IS NOT FALSE",
            "(Or (IsTrue a) (IsNotFalse b))",
        ),
        ("NOT a IS TRUE", "(Not (IsTrue a))"),
        ("a + 1 IS FALSE", "(IsFalse (Add a 1))"),
        // It sits on the level of `=`, which groups from the left.
        ("a = b IS TRUE", "(IsTrue (Eq a b))"),
        ("a IS TRUE = b", "(Eq (IsTrue a) b)"),
        ("a < b IS TRUE", "(IsTrue (Lt a b))"),
        // Parentheses around the keyword leave no node.
        ("a IS (TRUE)", "(IsTrue a)"),
        ("a IS NOT (NULL)", "(IsNotNull a)"),
        ("a IS NULL IS NOT TRUE", "(IsNotTrue (IsNull a))"),
        ("a IS TRUE IS NOT NULL", "(IsNotNull (IsTrue a))"),
        ("a IN (1, 2) IS FALSE", "(IsFalse (In a (1 2)))"),
        (
            "EXISTS (SELECT * FROM s) IS NOT TRUE",
            "(IsNotTrue (Exists [s]))",
        ),
        ("f(a IS TRUE, b)", "f((IsTrue a), b)"),
    ]);

    // `IS NOT TRUE` and `IS FALSE` differ when the operand is null, so they
    // must stay distinct in the tree.
    let (_, not_true) = where_clause("a IS NOT TRUE");
    let (_, is_false) = where_clause("a IS FALSE");
    assert!(matches!(
        not_true.kind,
        ExprKind::IsBoolean {
            value: true,
            negated: true,
            ..
        }
    ));
    assert!(matches!(
        is_false.kind,
        ExprKind::IsBoolean {
            value: false,
            negated: false,
            ..
        }
    ));

    let (sql, conjunction) = where_clause("t.a is not false AND b");
    let test = first_operand(conjunction);
    assert_eq!(&sql[test.span.start..test.span.end], "t.a is not false");

    let select = select("SELECT a IS TRUE AS yes FROM t GROUP BY a HAVING max(b) IS NOT FALSE");
    assert_eq!(render_projection(&select), ["(IsTrue a) AS yes"]);
    assert_eq!(
        render(select.having.as_ref().unwrap()),
        "(IsNotFalse max(b))"
    );
}

#[test]
fn is_errors() {
    // What follows `IS [NOT]` is read as an operand that binds tighter than
    // `=`, as in SQLite, and must then be exactly NULL, TRUE or FALSE. The
    // error covers the whole operand.
    let expected = "expected `NULL`, `TRUE` or `FALSE`";
    let wrong_tests = [
        ("a IS UNKNOWN", "UNKNOWN"),
        ("a IS b", "b"),
        ("a IS 1", "1"),
        ("a IS NOT NOT NULL", "NOT NULL"),
        ("a IS NOT NOT TRUE", "NOT TRUE"),
        // SQLite reads these as `a IS (TRUE < b)` and `a IS (NULL + 1)`,
        // which this parser cannot represent, so it rejects them.
        ("a IS TRUE < b", "TRUE < b"),
        ("FALSE IS TRUE < FALSE", "TRUE < FALSE"),
        ("a IS NULL + 1", "NULL + 1"),
        ("a IS NOT NULL COLLATE x", "NULL COLLATE x"),
        ("a IS (b)", "(b)"),
    ];
    for (condition, found) in wrong_tests {
        let message = format!("{expected}, found `{found}`");
        assert_condition_errors(&[(condition, &message, found)]);
    }

    assert_condition_errors(&[
        ("a IS", "expected an expression, found end of input", ""),
        ("a IS NOT", "expected an expression, found end of input", ""),
        (
            "a IS NOT DISTINCT FROM b",
            "expected an expression, found `DISTINCT`",
            "DISTINCT",
        ),
        (
            "a IS NULL NULL",
            "expected end of input, found `NULL`",
            "NULL",
        ),
        (
            "a IS TRUE TRUE",
            "expected end of input, found `TRUE`",
            "TRUE",
        ),
        ("IS TRUE", "expected an expression, found `IS`", "IS"),
        ("IS NULL", "expected an expression, found `IS`", "IS"),
        ("a = IS NULL", "expected an expression, found `IS`", "IS"),
    ]);
}

#[test]
fn blob_literals() {
    assert_shapes(&[
        ("a = x'0102'", "(Eq a x'0102')"),
        ("x'' = b", "(Eq x'' b)"),
        ("a IN (x'00', X'FF')", "(In a (x'00' x'ff'))"),
        ("f(x'01')", "f(x'01')"),
        ("-x'01'", "(Negate x'01')"),
        ("x'01' COLLATE c", "(Collate x'01' c)"),
        // Beside a column called `x`.
        ("x = x'01'", "(Eq x x'01')"),
        ("t.x = x'01'", "(Eq t.x x'01')"),
        ("x'01' + 1", "(Add x'01' 1)"),
    ]);

    let (sql, comparison) = where_clause("a = X'0aFf'");
    let ExprKind::Binary { right: blob, .. } = comparison.kind else {
        panic!("expected a comparison, got {comparison:?}");
    };
    assert_eq!(blob.kind, ExprKind::Blob(vec![0x0a, 0xff]));
    assert_eq!(&sql[blob.span.start..blob.span.end], "X'0aFf'");

    // A blob with the alias `x`.
    let select = select("SELECT x'01' x, x FROM x");
    assert_eq!(render_projection(&select), ["x'01' AS x", "x"]);
}

#[test]
fn blob_literal_errors() {
    let not_hex = "blob literal has a character that is not a hex digit";
    let odd = "blob literal has an odd number of hex digits";
    assert_condition_errors(&[
        ("a = x'0g'", not_hex, "x'0g'"),
        ("a = x'01 02'", not_hex, "x'01 02'"),
        ("a = X'é0'", not_hex, "X'é0'"),
        ("a = x'abc'", odd, "x'abc'"),
        ("a = x'0'", odd, "x'0'"),
        // A character that is not a hex digit is reported first.
        ("a = x'0g0'", not_hex, "x'0g0'"),
        ("a = x'01", "unterminated blob literal", "x'01"),
        // It ends at the first quote, so a doubled quote starts a string.
        (
            "a = x'01''02'",
            "expected end of input, found `'02'`",
            "'02'",
        ),
    ]);
    assert_errors(&[
        (
            "SELECT * FROM t WHERE a = x'01 AND b = 1",
            "unterminated blob literal",
            "x'01 AND b = 1",
        ),
        // A string after an unterminated blob holds its closing quote.
        (
            "SELECT * FROM t WHERE a = x'01 AND b = 'c'",
            not_hex,
            "x'01 AND b = '",
        ),
        (
            "SELECT x'01''02' FROM t",
            "expected `FROM`, found `'02'`",
            "'02'",
        ),
    ]);
}

#[test]
fn decimal_literal_errors() {
    let huge = format!("SELECT {}.0 FROM t", "9".repeat(400));
    let out_of_range = error(&huge);
    assert!(out_of_range.message.ends_with("is out of range"));
    assert_eq!(out_of_range.span, Span::new(7, 7 + 402));

    assert_errors(&[
        (
            "SELECT 1.5abc FROM t",
            "decimal literal `1.5abc` is not a valid number",
            "1.5abc",
        ),
        (
            "SELECT 12abc.5 FROM t",
            "decimal literal `12abc.5` is not a valid number",
            "12abc.5",
        ),
    ]);

    // Exponents. A number and the letters stuck to it are one bad literal,
    // and a sign joins it only before a digit.
    let not_valid = |text: &str| format!("decimal literal `{text}` is not a valid number");
    let out_of_range = |text: &str| format!("decimal literal `{text}` is out of range");
    let cases = [
        ("1e", not_valid("1e"), "1e"),
        ("1e+", not_valid("1e"), "1e"),
        ("1e+x", not_valid("1e"), "1e"),
        ("1E-", not_valid("1E"), "1E"),
        ("1e3x", not_valid("1e3x"), "1e3x"),
        ("1e3_0", not_valid("1e3_0"), "1e3_0"),
        ("1e+2x", not_valid("1e+2x"), "1e+2x"),
        ("1e3e4", not_valid("1e3e4"), "1e3e4"),
        ("1ee3", not_valid("1ee3"), "1ee3"),
        ("1e3.5", not_valid("1e3.5"), "1e3.5"),
        ("1.5e", not_valid("1.5e"), "1.5e"),
        ("1easy", not_valid("1easy"), "1easy"),
        ("1e999", out_of_range("1e999"), "1e999"),
        ("1.5E+999", out_of_range("1.5E+999"), "1.5E+999"),
        (
            "1e99999999999999999999",
            out_of_range("1e99999999999999999999"),
            "1e99999999999999999999",
        ),
        (
            "12abce3",
            "integer literal `12abce3` is not a valid number".to_string(),
            "12abce3",
        ),
        (
            "0x10",
            "integer literal `0x10` is not a valid number".to_string(),
            "0x10",
        ),
        // A sign joins only the `e` of a number's digits, so it is not taken
        // into a bad literal that merely ends in an `e`.
        (
            "0xe+1",
            "integer literal `0xe` is not a valid number".to_string(),
            "0xe",
        ),
        (
            "12abce-3",
            "integer literal `12abce` is not a valid number".to_string(),
            "12abce",
        ),
    ];
    for (literal, message, found) in cases {
        assert_errors(&[(&format!("SELECT {literal} FROM t"), &message, found)]);
    }
    assert_errors(&[
        ("SELECT 1.5e3.2 FROM t", "expected `FROM`, found `.`", "."),
        ("SELECT 1.e3 FROM t", "expected `FROM`, found `.`", "."),
    ]);
}

#[test]
fn casts() {
    assert_shapes(&[
        ("CAST(a AS INTEGER) = 1", "(Eq (Cast a Integer) 1)"),
        (
            "cast(a + 1 as real) * 2",
            "(Multiply (Cast (Add a 1) Real) 2)",
        ),
        ("CAST('12' AS Integer)", "(Cast '12' Integer)"),
        ("CAST(NULL AS TEXT)", "(Cast NULL Text)"),
        ("CAST(TRUE AS INTEGER)", "(Cast TRUE Integer)"),
        ("CAST(1.5 AS INTEGER)", "(Cast 1.5 Integer)"),
        ("CAST(7 AS REAL)", "(Cast 7 Real)"),
        ("CAST(CAST(a AS TEXT) AS REAL)", "(Cast (Cast a Text) Real)"),
        ("-CAST(a AS REAL)", "(Negate (Cast a Real))"),
        (
            "NOT CAST(a AS INTEGER) = 1",
            "(Not (Eq (Cast a Integer) 1))",
        ),
        (
            "CAST(a AS TEXT) IN ('x', 'y')",
            "(In (Cast a Text) ('x' 'y'))",
        ),
        (
            "CAST((SELECT max(b) FROM s) AS integer)",
            "(Cast (Subquery [s]) Integer)",
        ),
        (
            "CAST(a = b OR c AS INTEGER)",
            "(Cast (Or (Eq a b) c) Integer)",
        ),
        ("f(CAST(a AS TEXT), 1)", "f((Cast a Text), 1)"),
        ("CAST(a AS BLOB)", "(Cast a Blob)"),
        ("cast(a as boolean)", "(Cast a Boolean)"),
        ("CAST(x'01' AS TEXT)", "(Cast x'01' Text)"),
        (
            "CAST(CAST(a AS BLOB) AS BOOLEAN)",
            "(Cast (Cast a Blob) Boolean)",
        ),
        ("CAST(1 AS Boolean) IS TRUE", "(IsTrue (Cast 1 Boolean))"),
    ]);

    let (sql, sum) = where_clause("CAST(a AS TEXT) + 1");
    let ExprKind::Binary { left: cast, .. } = sum.kind else {
        panic!("expected a binary expression, got {sum:?}");
    };
    assert_eq!(&sql[cast.span.start..cast.span.end], "CAST(a AS TEXT)");
}

/// The type names are ordinary identifiers everywhere but after `AS` in a
/// `CAST`.
#[test]
fn type_names_are_not_reserved() {
    let select = select(
        "SELECT text, real, integer, CAST(text AS TEXT) text FROM text \
         WHERE text.real = integer(1)",
    );
    assert_eq!(
        render_projection(&select),
        ["text", "real", "integer", "(Cast text Text) AS text"]
    );
    assert_eq!(render_from_item(only_item(&select)), "text");
    assert_eq!(
        render(select.selection.as_ref().unwrap()),
        "(Eq text.real integer(1))"
    );

    let select = self::select(
        "SELECT blob, boolean b, CAST(blob AS BLOB) blob, CAST(boolean AS BOOLEAN) boolean \
         FROM blob AS boolean JOIN boolean blob ON blob.boolean = boolean(blob.blob)",
    );
    assert_eq!(
        render_projection(&select),
        [
            "blob",
            "boolean AS b",
            "(Cast blob Blob) AS blob",
            "(Cast boolean Boolean) AS boolean"
        ]
    );
    assert_eq!(
        render_from_item(only_item(&select)),
        "blob AS boolean Inner boolean AS blob ON (Eq blob.boolean boolean(blob.blob))"
    );

    // Quoted, a type name is a name like any other.
    let select = self::select("SELECT \"text\", CAST(\"text\" AS TEXT) \"integer\" FROM \"real\"");
    assert_eq!(
        render_projection(&select),
        ["\"text\"", "(Cast \"text\" Text) AS \"integer\""]
    );
    assert_eq!(render_from_item(only_item(&select)), "\"real\"");
}

#[test]
fn cast_errors() {
    let types = "expected `INTEGER`, `REAL`, `TEXT`, `BLOB` or `BOOLEAN`";
    let wrong_types = [
        ("CAST(a AS VARCHAR)", "VARCHAR"),
        ("CAST(a AS INT)", "INT"),
        ("CAST(a AS BOOL)", "BOOL"),
        ("CAST(a AS BINARY)", "BINARY"),
        ("CAST(a AS x'01')", "x'01'"),
        // A quoted word is a name, never a type name.
        ("CAST(a AS \"INTEGER\")", "\"INTEGER\""),
        ("CAST(a AS \"blob\")", "\"blob\""),
        ("CAST(a AS 'TEXT')", "'TEXT'"),
        ("CAST(a AS NULL)", "NULL"),
        ("CAST(a AS 1)", "1"),
        ("CAST(a AS)", ")"),
    ];
    for (condition, found) in wrong_types {
        let message = format!("{types}, found `{found}`");
        assert_condition_errors(&[(condition, &message, found)]);
    }

    assert_condition_errors(&[
        (
            "CAST(a AS",
            "expected `INTEGER`, `REAL`, `TEXT`, `BLOB` or `BOOLEAN`, found end of input",
            "",
        ),
        ("CAST(a AS INTEGER(10))", "expected `)`, found `(`", "("),
        ("CAST(a AS TEXT, 1)", "expected `)`, found `,`", ","),
        ("CAST(a AS TEXT", "expected `)`, found end of input", ""),
        ("CAST(a)", "expected `AS`, found `)`", ")"),
        ("CAST(a, TEXT)", "expected `AS`, found `,`", ","),
        ("CAST(a b AS TEXT)", "expected `AS`, found `b`", "b"),
        ("CAST a AS TEXT", "expected `(`, found `a`", "a"),
        ("CAST", "expected `(`, found end of input", ""),
        ("CAST()", "expected an expression, found `)`", ")"),
        ("CAST(AS TEXT)", "expected an expression, found `AS`", "AS"),
        ("CAST(* AS TEXT)", "expected an expression, found `*`", "*"),
    ]);
}

/// A chain of `AND`s or of `ORs` is one flat list, not a nest of pairs.
#[test]
fn and_or_chains_are_flat_lists() {
    assert_shapes(&[
        ("a AND b", "(And a b)"),
        ("a AND b AND c", "(And a b c)"),
        ("a OR b OR c OR d", "(Or a b c d)"),
        ("a OR b AND c", "(Or a (And b c))"),
        ("a AND b OR c AND d OR e", "(Or (And a b) (And c d) e)"),
        ("a AND (b OR c) AND d", "(And a (Or b c) d)"),
        ("(a OR b) AND c", "(And (Or a b) c)"),
        ("NOT a AND NOT b AND c", "(And (Not a) (Not b) c)"),
        (
            "a = 1 AND b IS NULL AND c IN (1, 2)",
            "(And (Eq a 1) (IsNull b) (In c (1 2)))",
        ),
        // Parenthesised groups of the same operator merge into the list...
        ("(a AND b) AND c", "(And a b c)"),
        ("a AND (b AND c)", "(And a b c)"),
        ("(a AND b) AND (c AND d)", "(And a b c d)"),
        ("a OR (b OR (c OR d))", "(Or a b c d)"),
        ("((a OR b)) OR c", "(Or a b c)"),
        // ...but only when nothing stands between them.
        ("NOT (a AND b) AND c", "(And (Not (And a b)) c)"),
        ("(a AND b) = c AND d", "(And (Eq (And a b) c) d)"),
        ("f(a AND b) AND c", "(And f((And a b)) c)"),
    ]);

    let (sql, chain) = where_clause("a = 1 AND (b OR c) AND d");
    let text = |span: Span| &sql[span.start..span.end];
    assert_eq!(text(chain.span), "a = 1 AND (b OR c) AND d");
    let ExprKind::Logical { op, operands } = &chain.kind else {
        panic!("expected a logical list, got {chain:?}");
    };
    assert_eq!(*op, LogicalOp::And);
    let spans: Vec<_> = operands.iter().map(|operand| text(operand.span)).collect();
    assert_eq!(spans, ["a = 1", "(b OR c)", "d"]);

    // A merged group keeps its parentheses in the span of the whole list.
    let (sql, merged) = where_clause("(a AND b) AND c");
    assert_eq!(&sql[merged.span.start..merged.span.end], "(a AND b) AND c");
}

/// A chain of `AND`s or `OR`s can be any length: it adds one level to the
/// tree, not one per operator.
#[test]
fn and_or_chains_are_not_limited_in_length() {
    for (keyword, expected_op) in [("AND", LogicalOp::And), ("OR", LogicalOp::Or)] {
        let terms: Vec<_> = (0..100_000).map(|number| format!("a = {number}")).collect();
        let (_, chain) = where_clause(&terms.join(&format!(" {keyword} ")));
        let ExprKind::Logical { op, operands } = chain.kind else {
            panic!("expected a logical list for {keyword}");
        };
        assert_eq!(op, expected_op);
        assert_eq!(operands.len(), 100_000);
        // The operands are in source order.
        for number in [0, 1, 49_999, 99_999] {
            assert_eq!(render(&operands[number]), format!("(Eq a {number})"));
        }
    }

    // The list is one taller than its tallest operand, which is still
    // limited: here each operand is a `+` chain.
    assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
        in_where(&format!("{0} AND {0} AND {0}", chain(operators)))
    });
    assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
        in_where(&format!("a OR ({}) OR b", chain(operators)))
    });

    // Parentheses still take expression depth, even though the groups merge
    // into one list: `(((a OR b) OR b) OR b)` and `a OR (a OR (a OR b))`.
    assert_limit(62, TOO_DEEP, |groups| {
        in_where(&format!(
            "{}a{}",
            "(".repeat(groups),
            " OR b)".repeat(groups)
        ))
    });
    assert_limit(31, TOO_DEEP, |groups| {
        in_where(&wrapped("a OR (", ")", groups, "b"))
    });
    let merged = shape(&format!("{}a{}", "(".repeat(62), " OR b)".repeat(62)));
    assert_eq!(merged, format!("(Or a{})", " b".repeat(62)));
}

#[test]
fn function_calls() {
    assert_shapes(&[
        ("count(*) > 1", "(Gt count(*) 1)"),
        ("now() = a", "(Eq now() a)"),
        ("lower(name) = 'x'", "(Eq lower(name) 'x')"),
        ("coalesce(a, t.b + 1, 'x')", "coalesce(a, (Add t.b 1), 'x')"),
        ("f(g(a), h())", "f(g(a), h())"),
        ("f(a, b + 1) * 2", "(Multiply f(a, (Add b 1)) 2)"),
        ("-f(a) + 1", "(Add (Negate f(a)) 1)"),
        ("NOT f(a) = 1", "(Not (Eq f(a) 1))"),
        ("f((a))", "f(a)"),
        ("f(a IN (1, 2), NOT b)", "f((In a (1 2)), (Not b))"),
        ("count(DISTINCT a) > 1", "(Gt count(DISTINCT a) 1)"),
        ("count(distinct a, b + 1)", "count(DISTINCT a, (Add b 1))"),
        ("sum(DISTINCT (a))", "sum(DISTINCT a)"),
        // The name is kept exactly as written.
        ("COUNT ( * ) > Sum(x)", "(Gt COUNT(*) Sum(x))"),
    ]);

    let (sql, sum) = where_clause("f(a, 1) + 2");
    let ExprKind::Binary { left: call, .. } = sum.kind else {
        panic!("expected a binary expression, got {sum:?}");
    };
    assert_eq!(&sql[call.span.start..call.span.end], "f(a, 1)");
    let ExprKind::Function { name, .. } = call.kind else {
        panic!("expected a function call, got {call:?}");
    };
    assert_eq!(&sql[name.span.start..name.span.end], "f");
}

#[test]
fn function_call_errors() {
    assert_condition_errors(&[
        ("f(1,)", "expected an expression, found `)`", ")"),
        ("f(,1)", "expected an expression, found `,`", ","),
        ("f(1", "expected `)`, found end of input", ""),
        ("f(", "expected an expression, found end of input", ""),
        ("f(*, 1)", "expected `)`, found `,`", ","),
        ("f(1, *)", "expected an expression, found `*`", "*"),
        ("f(*", "expected `)`, found end of input", ""),
        (
            "f(SELECT a FROM s)",
            "expected an expression, found `SELECT`",
            "SELECT",
        ),
        // DISTINCT comes first and needs at least one expression.
        (
            "count(DISTINCT *)",
            "expected an expression, found `*`",
            "*",
        ),
        ("count(DISTINCT)", "expected an expression, found `)`", ")"),
        (
            "f(a, DISTINCT b)",
            "expected an expression, found `DISTINCT`",
            "DISTINCT",
        ),
        (
            "f(DISTINCT DISTINCT a)",
            "expected an expression, found `DISTINCT`",
            "DISTINCT",
        ),
        // Only a bare name can be called.
        ("t.f(1)", "expected end of input, found `(`", "("),
        ("f(1)(2)", "expected end of input, found `(`", "("),
    ]);
}

#[test]
fn in_lists() {
    assert_shapes(&[
        ("a IN (1, 2, 3)", "(In a (1 2 3))"),
        ("a IN (1)", "(In a (1))"),
        (
            "a NOT IN ('x', b + 1) AND c",
            "(And (NotIn a ('x' (Add b 1))) c)",
        ),
        ("a + 1 IN (2, 3)", "(In (Add a 1) (2 3))"),
        ("NOT a IN (1, 2)", "(Not (In a (1 2)))"),
        ("a IN (1) IN (2)", "(In (In a (1)) (2))"),
        ("a IN (1, b IN (2, 3))", "(In a (1 (In b (2 3))))"),
        // As in SQLite, a list that is only a parenthesised subquery is that
        // subquery, not a list of one value.
        ("a IN ((SELECT x FROM s))", "(In a [s])"),
        ("a IN (((SELECT x FROM s)))", "(In a [s])"),
        ("a NOT IN ((SELECT x FROM s))", "(NotIn a [s])"),
        (
            "a IN ((SELECT x FROM s UNION SELECT y FROM r))",
            "(In a [s] Union [r])",
        ),
        // Anything more makes it a list holding a scalar subquery.
        ("a IN ((SELECT x FROM s), 2)", "(In a ((Subquery [s]) 2))"),
        ("a IN (2, (SELECT x FROM s))", "(In a (2 (Subquery [s])))"),
        (
            "a IN ((SELECT x FROM s) + 0)",
            "(In a ((Add (Subquery [s]) 0)))",
        ),
        (
            "a IN (-(SELECT x FROM s))",
            "(In a ((Negate (Subquery [s]))))",
        ),
        (
            "a IN ((SELECT x FROM s) COLLATE nocase)",
            "(In a ((Collate (Subquery [s]) nocase)))",
        ),
        ("a IN ((1 + 2), 3)", "(In a ((Add 1 2) 3))"),
    ]);

    let (sql, conjunction) = where_clause("a not in (1, 2) AND b");
    let list = first_operand(conjunction);
    assert_eq!(&sql[list.span.start..list.span.end], "a not in (1, 2)");

    let (sql, conjunction) = where_clause("a IN ((SELECT x FROM s)) AND b");
    let test = first_operand(conjunction);
    assert_eq!(
        &sql[test.span.start..test.span.end],
        "a IN ((SELECT x FROM s))"
    );

    let numbers: Vec<_> = (0..10_000).map(|number| number.to_string()).collect();
    let (_, long) = where_clause(&format!("a IN ({})", numbers.join(", ")));
    let ExprKind::InList { list, negated, .. } = long.kind else {
        panic!("expected an IN list");
    };
    assert_eq!((list.len(), negated), (10_000, false));
}

#[test]
fn in_list_errors() {
    assert_condition_errors(&[
        ("a IN (,)", "expected an expression, found `,`", ","),
        ("a IN (1,)", "expected an expression, found `)`", ")"),
        ("a IN (1, 2", "expected `)`, found end of input", ""),
        ("a IN (1 2)", "expected `)`, found `2`", "2"),
        ("a IN 1", "expected `(`, found `1`", "1"),
        ("a IN", "expected `(`, found end of input", ""),
    ]);
}

/// After an operand, `NOT` must start `NOT IN`, `NOT LIKE`, `NOT REGEXP` or
/// `NOT BETWEEN`.
#[test]
fn infix_not_errors() {
    let expected = "expected `IN`, `LIKE`, `REGEXP` or `BETWEEN`";
    for (condition, found) in [
        ("a NOT b", "b"),
        ("a NOT", ""),
        ("-a NOT = b", "="),
        ("a NOT NULL", "NULL"),
        ("a NOT NOT IN (1)", "NOT"),
        ("a NOT IS NULL", "IS"),
        ("a NOT COLLATE x", "COLLATE"),
    ] {
        let found_text = match found {
            "" => "end of input".to_string(),
            found => format!("`{found}`"),
        };
        let message = format!("{expected}, found {found_text}");
        assert_condition_errors(&[(condition, &message, found)]);
    }
}

#[test]
fn subquery_operator_precedence() {
    assert_shapes(&[
        ("a + 1 IN (SELECT x FROM s)", "(In (Add a 1) [s])"),
        ("-a IN (SELECT x FROM s)", "(In (Negate a) [s])"),
        ("NOT a IN (SELECT x FROM s)", "(Not (In a [s]))"),
        ("a NOT IN (SELECT x FROM s) AND b", "(And (NotIn a [s]) b)"),
        ("a IN (SELECT x FROM s) = b", "(Eq (In a [s]) b)"),
        ("a = b IN (SELECT x FROM s)", "(In (Eq a b) [s])"),
        (
            "a IN (SELECT x FROM s) NOT IN (SELECT y FROM r)",
            "(NotIn (In a [s]) [r])",
        ),
        ("NOT EXISTS (SELECT * FROM s)", "(Not (Exists [s]))"),
        (
            "a = 1 OR EXISTS (SELECT * FROM s) AND b",
            "(Or (Eq a 1) (And (Exists [s]) b))",
        ),
        (
            "EXISTS (SELECT * FROM s WHERE x IN (SELECT y FROM r WHERE z = 1))",
            "(Exists [s (In x [r (Eq z 1)])])",
        ),
    ]);
}

#[test]
fn scalar_subqueries() {
    assert_shapes(&[
        (
            "a = (SELECT max(b) FROM s) + 1",
            "(Eq a (Add (Subquery [s]) 1))",
        ),
        ("-(SELECT a FROM s)", "(Negate (Subquery [s]))"),
        ("((SELECT a FROM s))", "(Subquery [s])"),
        (
            "(SELECT a FROM s) IN (SELECT b FROM r)",
            "(In (Subquery [s]) [r])",
        ),
        ("f((SELECT a FROM s), 1)", "f((Subquery [s]), 1)"),
        (
            "(SELECT a FROM s WHERE b = (SELECT c FROM r)) > 0",
            "(Gt (Subquery [s (Eq b (Subquery [r]))]) 0)",
        ),
    ]);

    let (sql, comparison) = where_clause("a = (SELECT max(b) FROM s) + 1");
    let ExprKind::Binary { right: sum, .. } = comparison.kind else {
        panic!("expected a comparison, got {comparison:?}");
    };
    let ExprKind::Binary { left: subquery, .. } = sum.kind else {
        panic!("expected a sum, got {sum:?}");
    };
    let text = &sql[subquery.span.start..subquery.span.end];
    assert_eq!(text, "(SELECT max(b) FROM s)");
    let ExprKind::Subquery(subquery) = subquery.kind else {
        panic!("expected a subquery, got {subquery:?}");
    };
    assert_eq!(render_projection(&subquery.select), ["max(b)"]);

    let select = select("SELECT (SELECT count(*) FROM o WHERE o.uid = u.id) AS n FROM users u");
    assert_eq!(
        render_projection(&select),
        ["(Subquery [o (Eq o.uid u.id)]) AS n"]
    );
}

#[test]
fn expression_spans_cover_their_source_text() {
    let (sql, product) = where_clause("(a + 1) * -t.b");
    let text = |span: Span| &sql[span.start..span.end];
    assert_eq!(text(product.span), "(a + 1) * -t.b");

    let ExprKind::Binary { left, right, .. } = &product.kind else {
        panic!("expected a binary expression, got {product:?}");
    };
    assert_eq!(text(left.span), "(a + 1)");
    assert_eq!(text(right.span), "-t.b");

    let ExprKind::Unary { operand, .. } = &right.kind else {
        panic!("expected a unary expression, got {right:?}");
    };
    let ExprKind::Column {
        table: Some(table),
        name,
    } = &operand.kind
    else {
        panic!("expected a qualified column, got {operand:?}");
    };
    assert_eq!(text(operand.span), "t.b");
    assert_eq!(text(table.span), "t");
    assert_eq!(text(name.span), "b");
}

#[test]
fn table_aliases() {
    for sql in ["SELECT * FROM users u", "SELECT * FROM users AS u"] {
        let select = select(sql);
        let TableRef::Table {
            name,
            alias: Some(alias),
        } = &only_item(&select).table
        else {
            panic!("expected an aliased table for `{sql}`");
        };
        assert_eq!(name.schema, None);
        let name = &name.name;
        assert_eq!(&sql[name.span.start..name.span.end], "users");
        assert_eq!(&*alias.name, "u", "for `{sql}`");
        assert_eq!(&sql[alias.span.start..alias.span.end], "u");
    }

    // The alias does not swallow the clause that follows the table.
    let select = select("SELECT u.id FROM users u WHERE u.id = 1");
    assert_eq!(
        select.selection.as_ref().map(render).as_deref(),
        Some("(Eq u.id 1)")
    );
}

#[test]
fn subqueries_in_from() {
    let select = select(
        "SELECT d.n, e.id FROM (SELECT count(*) AS n FROM t WHERE a = 1) AS d \
         JOIN (SELECT * FROM s) e ON d.n = e.id \
         WHERE d.n > 0",
    );
    let item = only_item(&select);
    assert_eq!(
        render_from_item(item),
        "[t (Eq a 1)] AS d Inner [s] AS e ON (Eq d.n e.id)"
    );
    assert_eq!(render(select.selection.as_ref().unwrap()), "(Gt d.n 0)");

    let TableRef::Subquery { subquery, alias } = &item.table else {
        panic!("expected a subquery in FROM");
    };
    assert_eq!(render_projection(&subquery.select), ["count(*) AS n"]);
    assert_eq!(&*alias.name, "d");

    let nested = self::select("SELECT * FROM (SELECT * FROM (SELECT * FROM t) a) b");
    assert_eq!(render_from_item(only_item(&nested)), "[[t] AS a] AS b");
}

#[test]
fn subquery_in_from_errors() {
    assert_errors(&[
        (
            "SELECT * FROM (SELECT * FROM t)",
            "expected a subquery alias, found end of input",
            "",
        ),
        (
            "SELECT * FROM (SELECT * FROM t) WHERE a = 1",
            "expected a subquery alias, found `WHERE`",
            "WHERE",
        ),
        (
            "SELECT * FROM (SELECT * FROM t) AS",
            "expected a subquery alias, found end of input",
            "",
        ),
        (
            "SELECT * FROM t JOIN (SELECT * FROM s) ON t.a = 1",
            "expected a subquery alias, found `ON`",
            "ON",
        ),
        (
            "SELECT * FROM (SELECT * FROM t",
            "expected `)`, found end of input",
            "",
        ),
        ("SELECT * FROM (t)", "expected `SELECT`, found `t`", "t"),
        (
            "SELECT * FROM ((SELECT * FROM t)) x",
            "expected `SELECT`, found `(`",
            "(",
        ),
        ("SELECT * FROM ()", "expected `SELECT`, found `)`", ")"),
    ]);
}

#[test]
fn joins() {
    let kinds = [
        ("JOIN", JoinKind::Inner),
        ("INNER JOIN", JoinKind::Inner),
        ("LEFT JOIN", JoinKind::Left),
        ("LEFT OUTER JOIN", JoinKind::Left),
        ("RIGHT JOIN", JoinKind::Right),
        ("RIGHT OUTER JOIN", JoinKind::Right),
        ("FULL JOIN", JoinKind::Full),
        ("full outer join", JoinKind::Full),
    ];
    for (keywords, kind) in kinds {
        let sql = format!("SELECT * FROM a {keywords} b ON a.id = b.id");
        let select = select(&sql);
        let [join] = only_item(&select).joins.as_slice() else {
            panic!("expected one join for `{sql}`, got {:?}", select.from);
        };
        assert_eq!(join.kind, kind, "for `{sql}`");
        assert_eq!(render_table(&join.table), "b", "for `{sql}`");
        let on = join.on.as_ref().expect("join has a condition");
        assert_eq!(render(on), "(Eq a.id b.id)", "for `{sql}`");
    }
}

/// Describes each join as its kind, its table and its rendered condition.
fn describe_joins(select: &Select) -> Vec<(JoinKind, String, Option<String>)> {
    let item = only_item(select);
    let describe = |join: &sqlparse::ast::Join| {
        let on = join.on.as_ref().map(render);
        (join.kind, render_table(&join.table), on)
    };
    item.joins.iter().map(describe).collect()
}

#[test]
fn cross_joins() {
    let select = select("SELECT * FROM a CROSS JOIN b x LEFT JOIN c ON c.id = x.id cross join d");
    assert_eq!(
        describe_joins(&select),
        [
            (JoinKind::Cross, "b AS x".to_string(), None),
            (
                JoinKind::Left,
                "c".to_string(),
                Some("(Eq c.id x.id)".to_string())
            ),
            (JoinKind::Cross, "d".to_string(), None),
        ]
    );
}

#[test]
fn comma_joins() {
    let select = select("SELECT * FROM a, b AS x, c WHERE a.id = x.id");
    let from: Vec<_> = select.from.iter().map(render_from_item).collect();
    assert_eq!(from, ["a", "b AS x", "c"]);
    assert_eq!(render(select.selection.as_ref().unwrap()), "(Eq a.id x.id)");

    assert_errors(&[
        (
            "SELECT * FROM a,",
            "expected a table name, found end of input",
            "",
        ),
        (
            "SELECT * FROM a, WHERE a.id = 1",
            "expected a table name, found `WHERE`",
            "WHERE",
        ),
        (
            "SELECT * FROM a,, b",
            "expected a table name, found `,`",
            ",",
        ),
        (
            "SELECT * FROM a, b ON a.id = b.id",
            "expected end of input, found `ON`",
            "ON",
        ),
        (
            "SELECT * FROM a JOIN b, c ON a.id = b.id",
            "expected `ON`, found `,`",
            ",",
        ),
    ]);
}

/// A join belongs to the comma-separated item it is written in: in
/// `FROM a, b RIGHT JOIN c` the join applies to `b` alone.
#[test]
fn joins_bind_tighter_than_commas() {
    let select = select(
        "SELECT * FROM a, b x RIGHT JOIN c ON x.id = c.id CROSS JOIN d, \
         (SELECT * FROM e) f LEFT JOIN g ON g.id = f.id \
         WHERE a.id = x.id",
    );
    let from: Vec<_> = select.from.iter().map(render_from_item).collect();
    assert_eq!(
        from,
        [
            "a",
            "b AS x Right c ON (Eq x.id c.id) Cross d",
            "[e] AS f Left g ON (Eq g.id f.id)",
        ]
    );
    assert_eq!(render(select.selection.as_ref().unwrap()), "(Eq a.id x.id)");
}

#[test]
fn joins_are_kept_in_source_order() {
    let select = select(
        "SELECT * FROM a \
         LEFT JOIN b AS x ON a.id = x.id \
         FULL OUTER JOIN c y ON x.id = y.id AND y.n > 0 \
         WHERE a.id > 1",
    );
    assert_eq!(
        describe_joins(&select),
        [
            (
                JoinKind::Left,
                "b AS x".to_string(),
                Some("(Eq a.id x.id)".to_string())
            ),
            (
                JoinKind::Full,
                "c AS y".to_string(),
                Some("(And (Eq x.id y.id) (Gt y.n 0))".to_string())
            ),
        ]
    );
    assert_eq!(render(&select.selection.unwrap()), "(Gt a.id 1)");
}

/// Renders each `ORDER BY` item with its direction.
fn describe_order_by(query: &Query) -> Vec<(String, SortOrder)> {
    let describe = |item: &sqlparse::ast::OrderByItem| (render(&item.expr), item.order);
    query.order_by.iter().map(describe).collect()
}

#[test]
fn group_by_and_order_by() {
    let select = select("SELECT dept, count(*) FROM emp GROUP BY dept, lower(emp.region)");
    let group_by: Vec<_> = select.group_by.iter().map(render).collect();
    assert_eq!(group_by, ["dept", "lower(emp.region)"]);

    let ordered = query("SELECT * FROM t ORDER BY a, b DESC, c + 1 ASC");
    assert_eq!(
        describe_order_by(&ordered),
        [
            ("a".to_string(), SortOrder::Asc),
            ("b".to_string(), SortOrder::Desc),
            ("(Add c 1)".to_string(), SortOrder::Asc),
        ]
    );
    assert!(ordered.select.group_by.is_empty());
}

#[test]
fn having() {
    let grouped = query(
        "SELECT dept, count(*) FROM emp WHERE active = TRUE \
         GROUP BY dept HAVING count(*) > 1 AND max(salary) IS NOT NULL ORDER BY dept",
    );
    let select = &grouped.select;
    assert_eq!(
        render(select.having.as_ref().unwrap()),
        "(And (Gt count(*) 1) (IsNotNull max(salary)))"
    );
    assert_eq!(
        render(select.selection.as_ref().unwrap()),
        "(Eq active TRUE)"
    );
    assert_eq!(select.group_by.len(), 1);
    // ORDER BY belongs to the query, after HAVING.
    assert_eq!(grouped.order_by.len(), 1);

    // HAVING does not need a GROUP BY: all the rows then form one group.
    let ungrouped = query("SELECT count(*) FROM emp HAVING count(*) > 10 ORDER BY 1");
    assert_eq!(
        render(ungrouped.select.having.as_ref().unwrap()),
        "(Gt count(*) 10)"
    );
    assert!(ungrouped.select.group_by.is_empty());
    assert_eq!(ungrouped.order_by.len(), 1);

    // Each query has its own.
    let outer = self::select(
        "SELECT * FROM t WHERE a IN (SELECT b FROM s GROUP BY b HAVING sum(c) > 0) \
         GROUP BY a",
    );
    assert_eq!(outer.having, None);
    let ExprKind::InSubquery { subquery, .. } = outer.selection.unwrap().kind else {
        panic!("expected IN in the WHERE clause");
    };
    assert_eq!(
        render(subquery.select.having.as_ref().unwrap()),
        "(Gt sum(c) 0)"
    );
}

#[test]
fn having_errors() {
    assert_errors(&[
        (
            "SELECT * FROM t HAVING",
            "expected an expression, found end of input",
            "",
        ),
        (
            "SELECT * FROM t GROUP BY a HAVING ORDER BY a",
            "expected an expression, found `ORDER`",
            "ORDER",
        ),
        // HAVING comes after GROUP BY and before ORDER BY, once.
        (
            "SELECT * FROM t HAVING a > 1 GROUP BY a",
            "expected end of input, found `GROUP`",
            "GROUP",
        ),
        (
            "SELECT * FROM t ORDER BY a HAVING a > 1",
            "expected end of input, found `HAVING`",
            "HAVING",
        ),
        (
            "SELECT * FROM t HAVING a > 1 WHERE b = 1",
            "expected end of input, found `WHERE`",
            "WHERE",
        ),
        (
            "SELECT * FROM t HAVING a > 1 HAVING b > 1",
            "expected end of input, found `HAVING`",
            "HAVING",
        ),
        // It is a reserved word, so it is never taken for a name.
        (
            "SELECT * FROM having",
            "expected a table name, found `having`",
            "having",
        ),
        (
            "SELECT a having FROM t",
            "expected `FROM`, found `having`",
            "having",
        ),
    ]);
}

#[test]
fn bind_parameters() {
    assert_shapes(&[
        ("id = ?", "(Eq id ?)"),
        (
            "a = ?1 OR b = ?1 AND c = ?2",
            "(Or (Eq a ?1) (And (Eq b ?1) (Eq c ?2)))",
        ),
        (
            "age >= :min_age AND name LIKE :pattern",
            "(And (GtEq age :min_age) (Like name :pattern))",
        ),
        ("a = @a AND b = $b", "(And (Eq a @a) (Eq b $b))"),
        ("a IN (?, ?, ?)", "(In a (? ? ?))"),
        ("a BETWEEN ? AND ?", "(Between a ? ?)"),
        ("-? * ?2", "(Multiply (Negate ?) ?2)"),
        ("f(?, :x) IS NULL", "(IsNull f(?, :x))"),
        ("CAST(? AS INTEGER) = ?007", "(Eq (Cast ? Integer) ?7)"),
        // A name is any run of letters, digits and underscores.
        (
            ":1x = ?32766 AND :_ = $A_1",
            "(And (Eq :1x ?32766) (Eq :_ $A_1))",
        ),
    ]);

    let (sql, comparison) = where_clause("id = :user_id");
    let ExprKind::Binary {
        right: parameter, ..
    } = comparison.kind
    else {
        panic!("expected a comparison, got {comparison:?}");
    };
    assert_eq!(&sql[parameter.span.start..parameter.span.end], ":user_id");
    let named = |prefix: char, name: &str| {
        let name = name.to_string();
        ExprKind::Parameter(Parameter::Named { prefix, name })
    };
    assert_eq!(parameter.kind, named(':', "user_id"));

    // The prefix is part of which parameter it is.
    assert_eq!(where_clause("@a").1.kind, named('@', "a"));
    assert_eq!(where_clause("$a").1.kind, named('$', "a"));
    assert_eq!(
        where_clause("?").1.kind,
        ExprKind::Parameter(Parameter::Positional)
    );
    assert_eq!(
        where_clause("?12").1.kind,
        ExprKind::Parameter(Parameter::Numbered(12))
    );

    // They are expressions like any other. As in SQLite, only the digits
    // belong to a numbered parameter, so `?1abc` is `?1` with the alias `abc`.
    let query = query("SELECT ?, ?1abc, :name AS n FROM t ORDER BY ?2 LIMIT ? OFFSET :skip");
    assert_eq!(
        render_projection(&query.select),
        ["?", "?1 AS abc", ":name AS n"]
    );
    assert_eq!(
        describe_order_by(&query),
        [("?2".to_string(), SortOrder::Asc)]
    );
    let limit = Some(("?".to_string(), Some(":skip".to_string())));
    assert_eq!(describe_limit(&query), limit);
}

#[test]
fn bind_parameter_errors() {
    let out_of_range = "parameter number must be between ?1 and ?32766";
    assert_errors(&[
        ("SELECT ?0 FROM t", out_of_range, "?0"),
        ("SELECT ?32767 FROM t", out_of_range, "?32767"),
        (
            "SELECT ?99999999999999999999 FROM t",
            out_of_range,
            "?99999999999999999999",
        ),
        (
            "SELECT : FROM t",
            "expected a parameter name after `:`",
            ":",
        ),
        (
            "SELECT @ FROM t",
            "expected a parameter name after `@`",
            "@",
        ),
        (
            "SELECT $ FROM t",
            "expected a parameter name after `$`",
            "$",
        ),
        (
            "SELECT : a FROM t",
            "expected a parameter name after `:`",
            ":",
        ),
        ("SELECT :a:b FROM t", "expected `FROM`, found `:b`", ":b"),
        ("SELECT ? 1 FROM t", "expected `FROM`, found `1`", "1"),
        // A parameter stands for a value, not for a name.
        ("SELECT * FROM ?", "expected a table name, found `?`", "?"),
        (
            "SELECT * FROM t AS :a",
            "expected a table alias, found `:a`",
            ":a",
        ),
        (
            "SELECT a AS ?1 FROM t",
            "expected a column alias, found `?1`",
            "?1",
        ),
        (
            "SELECT * FROM t WHERE a COLLATE ?",
            "expected a collation name, found `?`",
            "?",
        ),
    ]);
}

/// The operators of a compound query, in order.
fn compound_ops(query: &Query) -> Vec<CompoundOp> {
    query.compounds.iter().map(|compound| compound.op).collect()
}

#[test]
fn union() {
    let two = query("SELECT a FROM t UNION SELECT b FROM s");
    assert_eq!(render_subquery(&two), "[t] Union [s]");
    assert_eq!(compound_ops(&two), [CompoundOp::Union]);
    assert_eq!(render_projection(&two.select), ["a"]);
    assert_eq!(render_projection(&two.compounds[0].select), ["b"]);
    assert!(two.order_by.is_empty());
    assert_eq!(two.limit, None);

    // ORDER BY and LIMIT belong to the whole query, not to the last SELECT.
    let three = query(
        "select a from t where a > 1 union all select b from s \
         UNION SELECT c FROM r WHERE c IS NULL ORDER BY 1 DESC LIMIT 10 OFFSET 5;",
    );
    assert_eq!(
        render_subquery(&three),
        "[t (Gt a 1)] UnionAll [s] Union [r (IsNull c)]"
    );
    assert_eq!(
        compound_ops(&three),
        [CompoundOp::UnionAll, CompoundOp::Union]
    );
    assert_eq!(
        describe_order_by(&three),
        [("1".to_string(), SortOrder::Desc)]
    );
    let limit = Some(("10".to_string(), Some("5".to_string())));
    assert_eq!(describe_limit(&three), limit);

    // Each SELECT keeps its own clauses up to HAVING.
    let clauses = query(
        "SELECT DISTINCT a FROM t JOIN u ON u.id = t.id GROUP BY a HAVING count(*) > 1 \
         UNION SELECT ALL b FROM s, r WHERE b = ? GROUP BY b",
    );
    let first = &clauses.select;
    assert!(first.distinct);
    assert_eq!(
        render_from_item(only_item(first)),
        "t Inner u ON (Eq u.id t.id)"
    );
    assert_eq!(first.group_by.len(), 1);
    assert_eq!(render(first.having.as_ref().unwrap()), "(Gt count(*) 1)");
    let second = &clauses.compounds[0].select;
    assert!(!second.distinct);
    assert_eq!(second.from.len(), 2);
    assert_eq!(render(second.selection.as_ref().unwrap()), "(Eq b ?)");
    assert_eq!(second.having, None);
}

#[test]
fn union_in_subqueries() {
    assert_shapes(&[
        (
            "a IN (SELECT x FROM s UNION SELECT y FROM r)",
            "(In a [s] Union [r])",
        ),
        (
            "EXISTS (SELECT * FROM s UNION ALL SELECT * FROM r WHERE z = 1)",
            "(Exists [s] UnionAll [r (Eq z 1)])",
        ),
        (
            "(SELECT a FROM s UNION SELECT b FROM r ORDER BY 1 LIMIT 1) > 0",
            "(Gt (Subquery [s] Union [r]) 0)",
        ),
    ]);

    let outer = query(
        "SELECT * FROM (SELECT a FROM t UNION ALL SELECT a FROM s ORDER BY a LIMIT 3) x \
         ORDER BY a DESC",
    );
    assert!(outer.compounds.is_empty());
    assert_eq!(outer.order_by[0].order, SortOrder::Desc);
    let item = only_item(&outer.select);
    assert_eq!(render_from_item(item), "[t] UnionAll [s] AS x");
    let TableRef::Subquery { subquery, .. } = &item.table else {
        panic!("expected a subquery in FROM");
    };
    assert_eq!(subquery.order_by[0].order, SortOrder::Asc);
    assert_eq!(describe_limit(subquery), Some(("3".to_string(), None)));
}

/// A chain of UNIONs is a flat list, so it can be any length.
#[test]
fn union_chains_are_not_limited_in_length() {
    let members: Vec<_> = (0..10_000)
        .map(|number| format!("SELECT {number} FROM t"))
        .collect();
    let query = query(&members.join(" UNION ALL "));
    assert_eq!(query.compounds.len(), 9_999);
    assert_eq!(render_projection(&query.select), ["0"]);
    for number in [0, 4_999, 9_998] {
        let compound = &query.compounds[number];
        assert_eq!(compound.op, CompoundOp::UnionAll);
        let projection = render_projection(&compound.select);
        assert_eq!(projection, [(number + 1).to_string()]);
    }
}

#[test]
fn union_errors() {
    assert_errors(&[
        (
            "SELECT a FROM t UNION",
            "expected `SELECT`, found end of input",
            "",
        ),
        (
            "SELECT a FROM t UNION ALL",
            "expected `SELECT`, found end of input",
            "",
        ),
        (
            "SELECT a FROM t UNION ALL ALL SELECT a FROM s",
            "expected `SELECT`, found `ALL`",
            "ALL",
        ),
        (
            "SELECT a FROM t UNION DISTINCT SELECT a FROM s",
            "expected `SELECT`, found `DISTINCT`",
            "DISTINCT",
        ),
        (
            "UNION SELECT a FROM t",
            "expected a statement, found `UNION`",
            "UNION",
        ),
        // The SELECTs of a compound query cannot be parenthesised.
        (
            "SELECT a FROM t UNION (SELECT a FROM s)",
            "expected `SELECT`, found `(`",
            "(",
        ),
        (
            "(SELECT a FROM t) UNION SELECT a FROM s",
            "expected a statement, found `(`",
            "(",
        ),
        // ORDER BY and LIMIT come once, after the last SELECT.
        (
            "SELECT a FROM t ORDER BY a UNION SELECT a FROM s",
            "expected end of input, found `UNION`",
            "UNION",
        ),
        (
            "SELECT a FROM t LIMIT 1 UNION SELECT a FROM s",
            "expected end of input, found `UNION`",
            "UNION",
        ),
        (
            "SELECT a FROM t UNION SELECT a FROM s ORDER BY a ORDER BY b",
            "expected end of input, found `ORDER`",
            "ORDER",
        ),
        // The other compound operators are not supported. INTERSECT is not a
        // reserved word, so it is read as a table alias.
        (
            "SELECT a FROM t INTERSECT SELECT a FROM s",
            "expected end of input, found `SELECT`",
            "SELECT",
        ),
        (
            "SELECT * FROM union",
            "expected a table name, found `union`",
            "union",
        ),
    ]);
}

#[test]
fn select_all() {
    let select = select("SELECT ALL a, b FROM t");
    assert!(!select.distinct);
    assert_eq!(render_projection(&select), ["a", "b"]);

    assert_errors(&[
        (
            "SELECT ALL DISTINCT a FROM t",
            "expected an expression, found `DISTINCT`",
            "DISTINCT",
        ),
        (
            "SELECT DISTINCT ALL a FROM t",
            "expected an expression, found `ALL`",
            "ALL",
        ),
        (
            "SELECT all FROM t",
            "expected an expression, found `FROM`",
            "FROM",
        ),
    ]);
}

#[test]
fn all_clauses_together() {
    let query = query(
        "SELECT u.name AS customer, sum(o.total) total, r.* FROM users u \
         LEFT JOIN orders o ON o.user_id = u.id \
         CROSS JOIN (SELECT max(rate) AS rate FROM rates) r \
         WHERE o.total > 100 AND u.id NOT IN (SELECT user_id FROM banned) \
           AND u.country IN ('NZ', 'AU') \
         GROUP BY u.name, r.rate \
         HAVING sum(o.total) > 1000.5 \
         ORDER BY sum(o.total) DESC, u.name \
         LIMIT 20 OFFSET 40;",
    );
    assert!(query.compounds.is_empty());
    let select = &query.select;
    assert_eq!(
        render_projection(select),
        ["u.name AS customer", "sum(o.total) AS total", "r.*"]
    );
    assert_eq!(render_table(&only_item(select).table), "users AS u");
    assert_eq!(
        describe_joins(select),
        [
            (
                JoinKind::Left,
                "orders AS o".to_string(),
                Some("(Eq o.user_id u.id)".to_string())
            ),
            (JoinKind::Cross, "[rates] AS r".to_string(), None),
        ]
    );
    assert_eq!(
        render(select.selection.as_ref().unwrap()),
        "(And (Gt o.total 100) (NotIn u.id [banned]) (In u.country ('NZ' 'AU')))"
    );
    let group_by: Vec<_> = select.group_by.iter().map(render).collect();
    assert_eq!(group_by, ["u.name", "r.rate"]);
    assert_eq!(
        render(select.having.as_ref().unwrap()),
        "(Gt sum(o.total) 1000.5)"
    );
    assert_eq!(
        describe_order_by(&query),
        [
            ("sum(o.total)".to_string(), SortOrder::Desc),
            ("u.name".to_string(), SortOrder::Asc),
        ]
    );
    let limit = Some(("20".to_string(), Some("40".to_string())));
    assert_eq!(describe_limit(&query), limit);
}

#[test]
fn correlated_exists_subquery() {
    let (sql, exists) =
        where_clause("EXISTS (SELECT * FROM orders o WHERE o.user_id = t.id) AND t.id > 0");
    let exists = first_operand(exists);
    assert_eq!(
        &sql[exists.span.start..exists.span.end],
        "EXISTS (SELECT * FROM orders o WHERE o.user_id = t.id)"
    );
    let ExprKind::Exists(subquery) = exists.kind else {
        panic!("expected EXISTS, got {exists:?}");
    };
    let select = &subquery.select;
    assert_eq!(select.projection, [SelectItem::Wildcard]);
    assert_eq!(render_from_item(only_item(select)), "orders AS o");
    assert_eq!(
        render(select.selection.as_ref().unwrap()),
        "(Eq o.user_id t.id)"
    );
}

#[test]
fn in_subquery() {
    for (operator, expected_negated) in [("IN", false), ("NOT IN", true), ("not in", true)] {
        let condition = format!("id {operator} (SELECT user_id FROM banned)");
        let (sql, membership) = where_clause(&condition);
        assert_eq!(&sql[membership.span.start..membership.span.end], condition);
        let ExprKind::InSubquery {
            expr,
            subquery,
            negated,
        } = membership.kind
        else {
            panic!("expected IN, got {membership:?}");
        };
        assert_eq!(render(&expr), "id");
        assert_eq!(negated, expected_negated, "for `{operator}`");
        assert_eq!(render_projection(&subquery.select), ["user_id"]);
    }
}

/// `x op ANY (subquery)`, `x op SOME (subquery)` and `x op ALL (subquery)`, after each
/// of the six comparisons, the words in any case; `SOME` gives `ANY`'s tree.
#[test]
fn quantified_comparisons() {
    let operators = [
        ("=", "Eq"),
        ("<>", "NotEq"),
        ("!=", "NotEq"),
        ("<", "Lt"),
        ("<=", "LtEq"),
        (">", "Gt"),
        (">=", "GtEq"),
    ];
    let quantifiers = [
        ("ANY", Quantifier::Any),
        ("any", Quantifier::Any),
        ("SOME", Quantifier::Any),
        ("sOmE", Quantifier::Any),
        ("ALL", Quantifier::All),
        ("all", Quantifier::All),
    ];
    for (operator, op) in operators {
        for (word, expected) in quantifiers {
            let condition = format!("price {operator} {word} (SELECT price FROM s WHERE k = 1)");
            let (sql, quantified) = where_clause(&condition);
            // The span runs from the operand to the closing parenthesis.
            assert_eq!(&sql[quantified.span.start..quantified.span.end], condition);
            assert_eq!(
                render(&quantified),
                format!("({op} {expected:?} price [s (Eq k 1)])"),
                "for `{condition}`"
            );
            let ExprKind::Quantified {
                left,
                quantifier,
                subquery,
                ..
            } = quantified.kind
            else {
                panic!("expected a quantified comparison for `{condition}`");
            };
            assert_eq!(quantifier, expected);
            assert_eq!(&sql[left.span.start..left.span.end], "price");
            assert_eq!(render_projection(&subquery.select), ["price"]);
        }
    }
    // Spaces and comments between the parts change nothing; the span still ends at the
    // closing parenthesis.
    let condition = "a>=ALL(SELECT b FROM s)";
    let (sql, quantified) = where_clause(condition);
    assert_eq!(&sql[quantified.span.start..quantified.span.end], condition);
    assert_eq!(render(&quantified), "(GtEq All a [s])");
    assert_eq!(
        shape("a < /* c */ some -- d\n (SELECT b FROM s)"),
        "(Lt Any a [s])"
    );
    // A subquery of every kind of query: a `UNION`, a tail, a join, a correlated one.
    assert_eq!(
        shape("a > ALL (SELECT b FROM s UNION ALL SELECT c FROM r)"),
        "(Gt All a [s] UnionAll [r])"
    );
    assert_eq!(
        shape("a = ANY (SELECT b FROM s JOIN r ON r.k = t.k ORDER BY b LIMIT 1)"),
        "(Eq Any a [s Inner r ON (Eq r.k t.k)])"
    );
    // In each place an expression stands.
    assert_eq!(
        render_projection(&select(
            "SELECT a > ALL (SELECT b FROM s) AS x, f(a = ANY (SELECT b FROM s)) FROM t"
        )),
        ["(Gt All a [s]) AS x", "f((Eq Any a [s]))"]
    );
    assert_eq!(
        render_from_item(only_item(&select(
            "SELECT * FROM t JOIN r ON r.a < SOME (SELECT b FROM s)"
        ))),
        "t Inner r ON (Lt Any r.a [s])"
    );
    let query = query(
        "SELECT * FROM t GROUP BY a HAVING count(*) >= ALL (SELECT c FROM s) \
         ORDER BY a <> ANY (SELECT c FROM s)",
    );
    assert_eq!(
        render(query.select.having.as_ref().unwrap()),
        "(GtEq All count(*) [s])"
    );
    assert_eq!(render(&query.order_by[0].expr), "(NotEq Any a [s])");
}

/// A quantified comparison has its operator's precedence: it is built where the
/// comparison would be, with the same left operand, and is then an operand like any
/// other.
#[test]
fn quantified_comparison_precedence() {
    assert_shapes(&[
        ("a + 1 > ALL (SELECT b FROM s)", "(Gt All (Add a 1) [s])"),
        ("- a > ALL (SELECT b FROM s)", "(Gt All (Negate a) [s])"),
        // `<` binds tighter than `=`, on either side.
        ("a = b > ANY (SELECT c FROM s)", "(Eq a (Gt Any b [s]))"),
        ("a = b < SOME (SELECT c FROM s)", "(Eq a (Lt Any b [s]))"),
        ("a < b = ANY (SELECT c FROM s)", "(Eq Any (Lt a b) [s])"),
        ("a = b = ANY (SELECT c FROM s)", "(Eq Any (Eq a b) [s])"),
        (
            "a <> b <> ALL (SELECT c FROM s)",
            "(NotEq All (NotEq a b) [s])",
        ),
        // A chain of them groups to the left, as the comparisons do.
        (
            "a < ANY (SELECT b FROM s) = ALL (SELECT c FROM r)",
            "(Eq All (Lt Any a [s]) [r])",
        ),
        (
            "a > ALL (SELECT b FROM s) > ANY (SELECT c FROM r)",
            "(Gt Any (Gt All a [s]) [r])",
        ),
        (
            "a = ANY (SELECT b FROM s) = ANY (SELECT c FROM r)",
            "(Eq Any (Eq Any a [s]) [r])",
        ),
        // And with the comparison after it, of its level or of a looser one.
        ("a < ALL (SELECT b FROM s) = c", "(Eq (Lt All a [s]) c)"),
        ("a = ALL (SELECT b FROM s) = c", "(Eq (Eq All a [s]) c)"),
        // Its subquery ends it, so a tighter operator after it takes it whole, as after
        // an `IN`: `a IN (1) < c` is `(a IN (1)) < c`.
        ("a = ANY (SELECT b FROM s) < c", "(Lt (Eq Any a [s]) c)"),
        ("a IN (SELECT b FROM s) < c", "(Lt (In a [s]) c)"),
        // `NOT`, `AND`, `OR`, `IS`, `COLLATE` and `IN` around it.
        ("NOT a = ANY (SELECT b FROM s)", "(Not (Eq Any a [s]))"),
        (
            "a = ANY (SELECT b FROM s) AND c OR d",
            "(Or (And (Eq Any a [s]) c) d)",
        ),
        (
            "a = ANY (SELECT b FROM s) IS TRUE",
            "(IsTrue (Eq Any a [s]))",
        ),
        (
            "a > ALL (SELECT b FROM s) IS NOT NULL",
            "(IsNotNull (Gt All a [s]))",
        ),
        (
            "a COLLATE nocase < ALL (SELECT b FROM s)",
            "(Lt All (Collate a nocase) [s])",
        ),
        (
            "a IN (1) = ANY (SELECT b FROM s)",
            "(Eq Any (In a (1)) [s])",
        ),
        (
            "(a = ANY (SELECT b FROM s)) IN (TRUE)",
            "(In (Eq Any a [s]) (TRUE))",
        ),
        (
            "a BETWEEN 1 AND 2 = ALL (SELECT b FROM s)",
            "(Eq All (Between a 1 2) [s])",
        ),
        // Nested: one in the subquery of another.
        (
            "a > ALL (SELECT b FROM s WHERE b < ANY (SELECT c FROM r))",
            "(Gt All a [s (Lt Any b [r])])",
        ),
    ]);
}

/// `any` and `some` are not reserved: they are names everywhere but directly after a
/// comparison and directly before `(`, and quoted they are names there too.
#[test]
fn any_and_some_are_names() {
    assert_eq!(
        render_projection(&select("SELECT any, some, any AS some FROM any")),
        ["any", "some", "any AS some"]
    );
    let select = select("SELECT any.some FROM some AS any WHERE any = 1");
    assert_eq!(render_projection(&select), ["any.some"]);
    assert_eq!(render_from_item(only_item(&select)), "some AS any");
    assert_eq!(render(select.selection.as_ref().unwrap()), "(Eq any 1)");
    assert_shapes(&[
        ("x = any", "(Eq x any)"),
        ("x = some.c", "(Eq x some.c)"),
        ("x < SOME", "(Lt x SOME)"),
        ("x = any AND y", "(And (Eq x any) y)"),
        // Quoted, a call of a function of that name.
        ("x = \"any\"(1)", "(Eq x \"any\"(1))"),
        ("x > \"some\"(1, 2)", "(Gt x \"some\"(1, 2))"),
        // A call anywhere but after a comparison.
        ("any(1) = x", "(Eq any(1) x)"),
        ("x + any(1) = 1", "(Eq (Add x any(1)) 1)"),
        ("f(any(1))", "f(any(1))"),
        ("x IN (some(1))", "(In x (some(1)))"),
        ("x LIKE any(1)", "(Like x any(1))"),
        ("NOT any(1)", "(Not any(1))"),
    ]);
}

#[test]
fn quantified_comparison_errors() {
    assert_condition_errors(&[
        ("x = ALL 1", "expected `(`, found `1`", "1"),
        ("x = ALL", "expected `(`, found end of input", ""),
        ("x <> ALL x", "expected `(`, found `x`", "x"),
        // No list form: the parenthesis must hold a query.
        ("x = ANY (1, 2)", "expected `SELECT`, found `1`", "1"),
        ("x = ANY ()", "expected `SELECT`, found `)`", ")"),
        ("x > SOME (?)", "expected `SELECT`, found `?`", "?"),
        // Nor doubled parentheses, which `IN` takes.
        (
            "x = ANY ((SELECT a FROM s))",
            "expected `SELECT`, found `(`",
            "(",
        ),
        // A bare `any` before `(` after a comparison is the quantifier, a call never.
        ("x = any(1)", "expected `SELECT`, found `1`", "1"),
        ("x = some(a)", "expected `SELECT`, found `a`", "a"),
        (
            "x = ALL (SELECT a FROM s",
            "expected `)`, found end of input",
            "",
        ),
        // After anything but a comparison, the errors of before.
        (
            "x + ALL (SELECT a FROM s)",
            "expected an expression, found `ALL`",
            "ALL",
        ),
        (
            "x LIKE ANY (SELECT a FROM s)",
            "expected an expression, found `SELECT`",
            "SELECT",
        ),
        (
            "x LIKE ALL (SELECT a FROM s)",
            "expected an expression, found `ALL`",
            "ALL",
        ),
        (
            "x IN ALL (SELECT a FROM s)",
            "expected `(`, found `ALL`",
            "ALL",
        ),
        (
            "x NOT = ANY (SELECT a FROM s)",
            "expected `IN`, `LIKE`, `REGEXP` or `BETWEEN`, found `=`",
            "=",
        ),
        // The quantifier stands on the right only.
        (
            "ANY (SELECT a FROM s) = x",
            "expected an expression, found `SELECT`",
            "SELECT",
        ),
        (
            "ALL (SELECT a FROM s) = x",
            "expected an expression, found `ALL`",
            "ALL",
        ),
    ]);
    // An assignment's `=` is not a comparison: the errors of before.
    assert_errors(&[
        (
            "UPDATE t SET a = ALL (SELECT b FROM s)",
            "expected an expression, found `ALL`",
            "ALL",
        ),
        (
            "UPDATE t SET a = ANY (SELECT b FROM s)",
            "expected an expression, found `SELECT`",
            "SELECT",
        ),
        (
            "UPDATE t SET a = SOME (SELECT b FROM s)",
            "expected an expression, found `SELECT`",
            "SELECT",
        ),
    ]);
    // But a comparison in the value takes one.
    assert_statements(&[(
        "UPDATE t SET a = b = ANY (SELECT c FROM s)",
        "Update t Set a = (Eq Any b [s])",
    )]);
}

/// Row values (`docs/sql-row-values-plan.md`, section 3): `(e1, e2, ...)`, two elements
/// or more, a node of its own wherever an expression stands. The parser checks neither
/// where a row stands nor the lengths of two rows: that is the SQL layer's.
#[test]
fn row_values() {
    assert_shapes(&[
        ("(a, b) = (1, 2)", "(Eq (Row a b) (Row 1 2))"),
        ("(a, b, c) <> (1, 2, 3)", "(NotEq (Row a b c) (Row 1 2 3))"),
        ("(a, b) < (1, 2)", "(Lt (Row a b) (Row 1 2))"),
        ("(a, b) <= (1, 2)", "(LtEq (Row a b) (Row 1 2))"),
        ("(a, b) > (?, ?)", "(Gt (Row a b) (Row ? ?))"),
        ("(a, b) >= (:x, ?2)", "(GtEq (Row a b) (Row :x ?2))"),
        ("(1, 2) < (a, b)", "(Lt (Row 1 2) (Row a b))"),
        // `(a)` is `a`, and parentheses around a row make no node.
        ("(a) = 1", "(Eq a 1)"),
        ("((a, b)) = (((1, 2)))", "(Eq (Row a b) (Row 1 2))"),
        ("(a, b) = (1)", "(Eq (Row a b) 1)"),
        // Each form a row may stand in.
        (
            "(a, b) BETWEEN (1, 2) AND (3, 4)",
            "(Between (Row a b) (Row 1 2) (Row 3 4))",
        ),
        (
            "(a, b) NOT BETWEEN (1, 2) AND (3, 4)",
            "(NotBetween (Row a b) (Row 1 2) (Row 3 4))",
        ),
        (
            "(a, b) IN ((1, 2), (3, 4))",
            "(In (Row a b) ((Row 1 2) (Row 3 4)))",
        ),
        ("(a, b) NOT IN ((1, 2))", "(NotIn (Row a b) ((Row 1 2)))"),
        ("(a, b) IN ()", "(In (Row a b) ())"),
        ("(a, b) IN (SELECT x, y FROM s)", "(In (Row a b) [s])"),
        // One parenthesised subquery is the subquery, as for one value.
        ("(a, b) IN ((SELECT x, y FROM s))", "(In (Row a b) [s])"),
        (
            "(a, b) NOT IN ((SELECT x, y FROM s), (1, 2))",
            "(NotIn (Row a b) ((Subquery [s]) (Row 1 2)))",
        ),
        (
            "(a, b) > ALL (SELECT x, y FROM s)",
            "(Gt All (Row a b) [s])",
        ),
        (
            "(a, b) = SOME (SELECT x, y FROM s)",
            "(Eq Any (Row a b) [s])",
        ),
        (
            "(a, b) = (SELECT x, y FROM s)",
            "(Eq (Row a b) (Subquery [s]))",
        ),
        (
            "(SELECT x, y FROM s) <> (a, b)",
            "(NotEq (Subquery [s]) (Row a b))",
        ),
        // Its elements are any expressions: a row, a comparison, a subquery, a call.
        ("((1, 2), 3) = (a, b)", "(Eq (Row (Row 1 2) 3) (Row a b))"),
        (
            "(a + 1, f(b), (SELECT c FROM s), - d, e COLLATE nocase) = (1, 2, 3, 4, 'e')",
            "(Eq (Row (Add a 1) f(b) (Subquery [s]) (Negate d) (Collate e nocase)) \
             (Row 1 2 3 4 'e'))",
        ),
        (
            "((a, b) = (1, 2), c) = (TRUE, 3)",
            "(Eq (Row (Eq (Row a b) (Row 1 2)) c) (Row TRUE 3))",
        ),
        (
            "(a OR b, NOT c, d IS NULL) = (TRUE, FALSE, TRUE)",
            "(Eq (Row (Or a b) (Not c) (IsNull d)) (Row TRUE FALSE TRUE))",
        ),
        // Where no row may stand, it still parses: the layer refuses it.
        ("(a, b) + 1", "(Add (Row a b) 1)"),
        ("(a, b) IS NULL", "(IsNull (Row a b))"),
        ("(a, b) LIKE (1, 2)", "(Like (Row a b) (Row 1 2))"),
        ("f((a, b))", "f((Row a b))"),
        ("1 IN ((1, 2), 3)", "(In 1 ((Row 1 2) 3))"),
        ("(a, b) = (1, 2, 3)", "(Eq (Row a b) (Row 1 2 3))"),
    ]);
    // A row of many elements is one level, however many.
    let many: Vec<String> = (0..1_000).map(|i| i.to_string()).collect();
    let condition = format!("({}) = ({})", many.join(", "), many.join(","));
    let Expr {
        kind: ExprKind::Binary { left, .. },
        ..
    } = where_clause(&condition).1
    else {
        panic!("expected a comparison");
    };
    let ExprKind::Row(elements) = &left.kind else {
        panic!("expected a row");
    };
    assert_eq!(elements.len(), 1_000);
    // Its span runs from `(` to `)`, parentheses around it included.
    for condition in ["(a, b)", "( a ,b )", "((a, b))", "((a, 1 + 2), b)"] {
        let (sql, row) = where_clause(condition);
        assert_eq!(&sql[row.span.start..row.span.end], condition);
    }
    let (sql, row) = where_clause("(a, (b), c + 1)");
    let ExprKind::Row(elements) = &row.kind else {
        panic!("expected a row");
    };
    let spans: Vec<&str> = (elements.iter())
        .map(|e| &sql[e.span.start..e.span.end])
        .collect();
    assert_eq!(spans, ["a", "(b)", "c + 1"]);
    // In each place an expression stands.
    let query = query(
        "SELECT (a, b), f((a, b)) AS x FROM t JOIN r ON (t.a, t.b) = (r.a, r.b) \
         GROUP BY (a, b) HAVING (a, b) > (1, 2) ORDER BY (a, b) DESC LIMIT (1, 2)",
    );
    assert_eq!(
        render_projection(&query.select),
        ["(Row a b)", "f((Row a b)) AS x"]
    );
    assert_eq!(
        render_from_item(only_item(&query.select)),
        "t Inner r ON (Eq (Row t.a t.b) (Row r.a r.b))"
    );
    assert_eq!(render(&query.select.group_by[0]), "(Row a b)");
    assert_eq!(render(&query.order_by[0].expr), "(Row a b)");
    assert_eq!(render(&query.limit.unwrap().count), "(Row 1 2)");
    assert_statements(&[(
        "INSERT INTO t VALUES ((1, 2), 3)",
        "Insert t Values ((Row 1 2), 3)",
    )]);
}

/// A row value is a prefix expression, so the operators around it group as they do
/// around a value in parentheses.
#[test]
fn row_value_precedence() {
    assert_shapes(&[
        ("(a, b) = (1, 2) AND c", "(And (Eq (Row a b) (Row 1 2)) c)"),
        ("c OR (a, b) = (1, 2)", "(Or c (Eq (Row a b) (Row 1 2)))"),
        ("NOT (a, b) = (1, 2)", "(Not (Eq (Row a b) (Row 1 2)))"),
        (
            "(a, b) < (1, 2) = TRUE",
            "(Eq (Lt (Row a b) (Row 1 2)) TRUE)",
        ),
        (
            "TRUE = (a, b) < (1, 2)",
            "(Eq TRUE (Lt (Row a b) (Row 1 2)))",
        ),
        (
            "(a, b) = (1, 2) = (3, 4)",
            "(Eq (Eq (Row a b) (Row 1 2)) (Row 3 4))",
        ),
        (
            "(a, b) BETWEEN (1, 2) AND (3, 4) AND c",
            "(And (Between (Row a b) (Row 1 2) (Row 3 4)) c)",
        ),
        (
            "(a, b) IN ((1, 2)) IS TRUE",
            "(IsTrue (In (Row a b) ((Row 1 2))))",
        ),
        ("- (a, b)", "(Negate (Row a b))"),
        ("(a, b) COLLATE nocase", "(Collate (Row a b) nocase)"),
    ]);
}

#[test]
fn row_value_errors() {
    assert_condition_errors(&[
        ("()", "expected an expression, found `)`", ")"),
        ("(1,)", "expected an expression, found `)`", ")"),
        ("(1, 2", "expected `,` or `)`, found end of input", ""),
        ("(,1)", "expected an expression, found `,`", ","),
        ("(1, 2 3)", "expected `,` or `)`, found `3`", "3"),
        ("(1, , 2)", "expected an expression, found `,`", ","),
        ("(a, b) = ()", "expected an expression, found `)`", ")"),
        // A row is no list of `IN`'s: `IN` takes its own parentheses.
        ("a IN (1, 2", "expected `)`, found end of input", ""),
    ]);
}

#[test]
fn subqueries_have_their_own_clauses() {
    let query = query(
        "SELECT EXISTS (SELECT * FROM s) FROM t \
         JOIN r ON r.id IN (SELECT id FROM q) \
         WHERE a IN (SELECT b FROM s JOIN p ON p.id = s.id GROUP BY b ORDER BY b DESC) \
         ORDER BY a",
    );
    assert_eq!(render_projection(&query.select), ["(Exists [s])"]);
    assert_eq!(
        render_from_item(only_item(&query.select)),
        "t Inner r ON (In r.id [q])"
    );
    assert_eq!(query.order_by.len(), 1);
    assert!(query.select.group_by.is_empty());

    let ExprKind::InSubquery { subquery, .. } = query.select.selection.unwrap().kind else {
        panic!("expected IN in the WHERE clause");
    };
    assert_eq!(only_item(&subquery.select).joins.len(), 1);
    assert_eq!(subquery.select.group_by.len(), 1);
    assert_eq!(subquery.order_by[0].order, SortOrder::Desc);
}

#[test]
fn syntax_errors() {
    assert_errors_at(&[
        (
            "",
            "expected a statement, found end of input",
            Span::new(0, 0),
        ),
        (
            "UPDATE t",
            "expected `SET`, found end of input",
            Span::new(8, 8),
        ),
        (
            "INSERT INTO t",
            "expected `VALUES` or `SELECT`, found end of input",
            Span::new(13, 13),
        ),
        (
            "(SELECT * FROM t)",
            "expected a statement, found `(`",
            Span::new(0, 1),
        ),
        (
            "SELECT FROM t",
            "expected an expression, found `FROM`",
            Span::new(7, 11),
        ),
        (
            "SELECT a, FROM t",
            "expected an expression, found `FROM`",
            Span::new(10, 14),
        ),
        (
            "SELECT a",
            "expected `FROM`, found end of input",
            Span::new(8, 8),
        ),
        (
            "SELECT * FROM",
            "expected a table name, found end of input",
            Span::new(13, 13),
        ),
        (
            "SELECT * FROM 'users'",
            "expected a table name, found `'users'`",
            Span::new(14, 21),
        ),
        (
            "SELECT a FROM t u garbage",
            "expected end of input, found `garbage`",
            Span::new(18, 25),
        ),
        (
            "SELECT * FROM t; SELECT * FROM t",
            "expected end of input, found `SELECT`",
            Span::new(17, 23),
        ),
        (
            "SELECT * FROM t WHERE",
            "expected an expression, found end of input",
            Span::new(21, 21),
        ),
        (
            "SELECT * FROM t WHERE a +",
            "expected an expression, found end of input",
            Span::new(25, 25),
        ),
        (
            "SELECT * FROM t WHERE (a + 1",
            "expected `)`, found end of input",
            Span::new(28, 28),
        ),
        (
            "SELECT * FROM t WHERE a 1",
            "expected end of input, found `1`",
            Span::new(24, 25),
        ),
    ]);
}

#[test]
fn table_and_column_reference_errors() {
    assert_errors(&[
        (
            "SELECT * FROM users AS",
            "expected a table alias, found end of input",
            "",
        ),
        (
            "SELECT * FROM users AS WHERE a = 1",
            "expected a table alias, found `WHERE`",
            "WHERE",
        ),
        ("SELECT a.b.c FROM t", "expected `FROM`, found `.`", "."),
        ("SELECT 1. FROM t", "expected `FROM`, found `.`", "."),
        ("SELECT .5 FROM t", "expected an expression, found `.`", "."),
        ("SELECT 1.5.2 FROM t", "expected `FROM`, found `.`", "."),
        // A table's name has at most two parts, and a column's table none
        // but the table.
        (
            "SELECT * FROM a.b.c",
            "expected end of input, found `.`",
            ".",
        ),
        ("SELECT s.t.* FROM t", "expected `FROM`, found `.`", "."),
        (
            "SELECT * FROM s.t WHERE s.t.c = 1",
            "expected end of input, found `.`",
            ".",
        ),
        (
            "SELECT * FROM s.",
            "expected a table name, found end of input",
            "",
        ),
        (
            "SELECT * FROM s.'t'",
            "expected a table name, found `'t'`",
            "'t'",
        ),
        ("SELECT * FROM .t", "expected a table name, found `.`", "."),
        (
            "SELECT * FROM t JOIN a.b.c ON 1 = 1",
            "expected `ON`, found `.`",
            ".",
        ),
        (
            "SELECT * FROM (SELECT * FROM a.b.c) x",
            "expected `)`, found `.`",
            ".",
        ),
    ]);
}

#[test]
fn join_errors() {
    assert_errors(&[
        (
            "SELECT * FROM a LEFT JOIN b",
            "expected `ON`, found end of input",
            "",
        ),
        (
            "SELECT * FROM a LEFT JOIN b WHERE a.id = 1",
            "expected `ON`, found `WHERE`",
            "WHERE",
        ),
        (
            "SELECT * FROM a LEFT b ON a.id = 1",
            "expected `JOIN`, found `b`",
            "b",
        ),
        (
            "SELECT * FROM a INNER OUTER JOIN b ON a.id = b.id",
            "expected `JOIN`, found `OUTER`",
            "OUTER",
        ),
        (
            "SELECT * FROM a OUTER JOIN b ON a.id = b.id",
            "expected end of input, found `OUTER`",
            "OUTER",
        ),
        (
            "SELECT * FROM a JOIN ON a.id = 1",
            "expected a table name, found `ON`",
            "ON",
        ),
        (
            "SELECT * FROM a JOIN b ON",
            "expected an expression, found end of input",
            "",
        ),
        // A cross join takes no condition and no OUTER.
        (
            "SELECT * FROM a CROSS JOIN b ON a.id = b.id",
            "expected end of input, found `ON`",
            "ON",
        ),
        (
            "SELECT * FROM a CROSS OUTER JOIN b",
            "expected `JOIN`, found `OUTER`",
            "OUTER",
        ),
        ("SELECT * FROM a CROSS b", "expected `JOIN`, found `b`", "b"),
        (
            "SELECT * FROM a CROSS JOIN",
            "expected a table name, found end of input",
            "",
        ),
    ]);
}

#[test]
fn clause_errors() {
    assert_errors(&[
        ("SELECT * FROM t ORDER a", "expected `BY`, found `a`", "a"),
        (
            "SELECT * FROM t GROUP BY",
            "expected an expression, found end of input",
            "",
        ),
        (
            "SELECT * FROM t ORDER BY a,",
            "expected an expression, found end of input",
            "",
        ),
        (
            "SELECT * FROM t ORDER BY a DESC ASC",
            "expected end of input, found `ASC`",
            "ASC",
        ),
        // Clauses must come in the order JOIN, WHERE, GROUP BY, HAVING,
        // ORDER BY, LIMIT.
        (
            "SELECT * FROM t ORDER BY a GROUP BY a",
            "expected end of input, found `GROUP`",
            "GROUP",
        ),
        (
            "SELECT * FROM t GROUP BY a WHERE a = 1",
            "expected end of input, found `WHERE`",
            "WHERE",
        ),
        (
            "SELECT * FROM t WHERE a = 1 JOIN s ON s.a = t.a",
            "expected end of input, found `JOIN`",
            "JOIN",
        ),
    ]);
}

#[test]
fn subquery_errors() {
    assert_condition_errors(&[
        (
            "EXISTS (SELECT * FROM s",
            "expected `)`, found end of input",
            "",
        ),
        ("EXISTS (SELECT * FROM s;)", "expected `)`, found `;`", ";"),
        ("EXISTS s", "expected `(`, found `s`", "s"),
        ("EXISTS ()", "expected `SELECT`, found `)`", ")"),
        ("EXISTS (1)", "expected `SELECT`, found `1`", "1"),
        (
            "EXISTS ((SELECT * FROM s))",
            "expected `SELECT`, found `(`",
            "(",
        ),
        (
            "a IN SELECT b FROM s",
            "expected `(`, found `SELECT`",
            "SELECT",
        ),
        (
            "a IN (SELECT b FROM s, 2)",
            "expected a table name, found `2`",
            "2",
        ),
        (
            "a = (SELECT b FROM s",
            "expected `)`, found end of input",
            "",
        ),
        (
            "a = (SELECT b FROM s) x",
            "expected end of input, found `x`",
            "x",
        ),
        (
            "a = SELECT b FROM s",
            "expected an expression, found `SELECT`",
            "SELECT",
        ),
    ]);
}

/// Letters outside ASCII stand in a bare name, wherever a name can.
#[test]
fn names_outside_ascii() {
    let sql = "SELECT café, größe_2 AS straße, 表.名 FROM 表 JOIN π ON π.x = längd(é) \
               WHERE ville COLLATE français";
    let select = select(sql);
    assert_eq!(
        render_projection(&select),
        ["café", "größe_2 AS straße", "表.名"]
    );
    assert_eq!(
        render_from_item(only_item(&select)),
        "表 Inner π ON (Eq π.x längd(é))"
    );
    assert_eq!(
        render(select.selection.as_ref().unwrap()),
        "(Collate ville français)"
    );

    // Spans are in bytes.
    let SelectItem::Expr { expr, alias } = &select.projection[1] else {
        panic!("expected an expression, got {:?}", select.projection[1]);
    };
    let alias = alias.as_ref().expect("item has an alias");
    assert_eq!((alias.span, alias.quoted), (Span::new(27, 34), false));
    assert_eq!(&sql[alias.span.start..alias.span.end], "straße");
    assert_eq!(expr.span, Span::new(14, 23));
}

#[test]
fn lexical_errors() {
    assert_errors_at(&[
        (
            "SELECT * FROM t WHERE a = 'abc",
            "unterminated string literal",
            Span::new(26, 30),
        ),
        (
            "SELECT 99999999999999999999 FROM t",
            "integer literal `99999999999999999999` is out of range",
            Span::new(7, 27),
        ),
        (
            "SELECT 12abc FROM t",
            "integer literal `12abc` is not a valid number",
            Span::new(7, 12),
        ),
        (
            "SELECT € FROM t",
            "unexpected character `€`",
            Span::new(7, 10),
        ),
        (
            "SELECT 12é FROM t",
            "integer literal `12é` is not a valid number",
            Span::new(7, 11),
        ),
        // Symbols, and marks and joiners that are not letters, outside ASCII.
        (
            "SELECT a·b FROM t",
            "unexpected character `·`",
            Span::new(8, 10),
        ),
        (
            "SELECT cafe\u{301} FROM t",
            "unexpected character `\u{301}`",
            Span::new(11, 13),
        ),
        (
            "SELECT नमस्ते FROM t",
            "unexpected character `\u{94d}`",
            Span::new(16, 19),
        ),
        (
            "SELECT می\u{200c}خواهم FROM t",
            "unexpected character `\u{200c}`",
            Span::new(11, 14),
        ),
        (
            "\u{feff}SELECT a FROM t",
            "unexpected character `\u{feff}`",
            Span::new(0, 3),
        ),
        // The Hangul fillers are letters by Rust's test but invisible, so
        // they are no part of a bare name, at its start or inside it.
        (
            "SELECT a\u{3164} FROM t",
            "unexpected character `\u{3164}`",
            Span::new(8, 11),
        ),
        (
            "SELECT \u{115F}a FROM t",
            "unexpected character `\u{115F}`",
            Span::new(7, 10),
        ),
        (
            "SELECT a\u{1160}b FROM t",
            "unexpected character `\u{1160}`",
            Span::new(8, 11),
        ),
        (
            "SELECT a FROM t WHERE b = \u{FFA0}",
            "unexpected character `\u{FFA0}`",
            Span::new(26, 29),
        ),
        (
            "SELECT a ! b FROM t",
            "unexpected character `!`",
            Span::new(9, 10),
        ),
    ]);
}

const TOO_DEEP: &str = "expression is nested too deeply";

/// The parser's limit on the height of an expression tree. A chain of binary
/// operators one shorter than this is the longest that parses.
const MAX_HEIGHT: usize = 128;
const SUBQUERIES_TOO_DEEP: &str = "subqueries are nested too deeply";

/// `inner` wrapped in `depth` layers of `open` ... `close`.
fn wrapped(open: &str, close: &str, depth: usize, inner: &str) -> String {
    format!("{}{inner}{}", open.repeat(depth), close.repeat(depth))
}

fn parenthesised(depth: usize, condition: &str) -> String {
    wrapped("(", ")", depth, condition)
}

/// `1 + 1 + ...` with the given number of operators.
fn chain(operators: usize) -> String {
    format!("1{}", " + 1".repeat(operators))
}

/// `"t"."a" + "t"."a" + ...` with the given number of operators.
fn quoted_chain(operators: usize) -> String {
    format!("\"t\".\"a\"{}", " + \"t\".\"a\"".repeat(operators))
}

/// `condition` wrapped in the given number of nested `EXISTS` subqueries,
/// each of which holds the next in a join condition.
fn nested_exists(levels: usize, condition: &str) -> String {
    wrapped("EXISTS (SELECT * FROM a JOIN b ON ", ")", levels, condition)
}

/// `condition` wrapped in the given number of nested quantified comparisons, each of
/// which holds the next in its subquery's `WHERE`.
fn nested_quantified(levels: usize, condition: &str) -> String {
    wrapped("a > ALL (SELECT b FROM s WHERE ", ")", levels, condition)
}

/// `a` followed by the given number of quantified comparisons, each taking the one
/// before it as its operand.
fn quantified_chain(operators: usize) -> String {
    format!("a{}", " = ANY (SELECT b FROM s)".repeat(operators))
}

/// `innermost` wrapped in the given number of subqueries in `FROM`.
fn nested_in_from(levels: usize, innermost: &str) -> String {
    let open = "SELECT * FROM (".repeat(levels);
    format!("{open}{innermost}{}", ") x".repeat(levels))
}

fn in_where(condition: &str) -> String {
    format!("SELECT * FROM t WHERE {condition}")
}

/// Checks that `sql(limit)` parses, that `sql(limit + 1)` fails with
/// `message`, and that far past the limit fails the same way instead of
/// overflowing the stack.
fn assert_limit(limit: usize, message: &str, sql: impl Fn(usize) -> String) {
    let at_limit = sql(limit);
    if let Err(error) = parse(&at_limit) {
        panic!("{limit} levels should parse, got: {error}\n{at_limit}");
    }
    let over_limit = sql(limit + 1);
    assert_eq!(error(&over_limit).message, message, "for {over_limit}");
    assert_eq!(error(&sql(20_000)).message, message);
}

#[test]
fn expression_depth_is_limited() {
    assert_limit(63, TOO_DEEP, |depth| in_where(&parenthesised(depth, "1")));
    assert_limit(63, TOO_DEEP, |depth| {
        in_where(&format!("{}1", "NOT ".repeat(depth)))
    });
    assert_limit(63, TOO_DEEP, |depth| {
        format!("SELECT {}1 FROM t", "- ".repeat(depth))
    });

    // The limit counts levels of parser recursion, not parentheses. A
    // parenthesised right operand takes two: the operand, then its inside.
    assert_limit(31, TOO_DEEP, |depth| {
        in_where(&wrapped("1 + (", ")", depth, "1"))
    });
    assert_limit(63, TOO_DEEP, |depth| {
        in_where(&wrapped("CAST(", " AS TEXT)", depth, "1"))
    });
    // A BETWEEN nested in the low bound of a BETWEEN takes one level.
    assert_limit(63, TOO_DEEP, |depth| {
        in_where(&wrapped("1 BETWEEN ", " AND 1", depth, "1"))
    });
    // So does a function call or an IN list: the list, then each element.
    assert_limit(31, TOO_DEEP, |depth| {
        in_where(&wrapped("f(", ")", depth, "1"))
    });
    assert_limit(31, TOO_DEEP, |depth| {
        in_where(&wrapped("1 IN (2, ", ")", depth, "1"))
    });
    // A row value (`docs/sql-row-values-plan.md`, section 3): its first element is
    // parsed as plain parentheses are, before the comma says it is a row, and the row
    // then takes a level of its own beside each later element's, as an argument list
    // does. So rows nested through their first elements stop one short of plain
    // parentheses, and through their later elements at 31.
    assert_limit(62, TOO_DEEP, |depth| {
        in_where(&wrapped("(", ", 2)", depth, "1"))
    });
    assert_limit(31, TOO_DEEP, |depth| {
        in_where(&wrapped("(1, ", ")", depth, "1"))
    });
    assert_limit(31, TOO_DEEP, |depth| {
        in_where(&wrapped("(1, ", ", 2)", depth, "1"))
    });
    // A row of rows nested through the comparison in an element.
    assert_limit(31, TOO_DEEP, |depth| {
        in_where(&wrapped("(1, ", ") = (1, 2)", depth, "1"))
    });
    // The error is at the place the budget ran out.
    let sql = in_where(&wrapped("(1, ", ")", 32, "1"));
    let too_deep = error(&sql);
    assert_eq!(&sql[too_deep.span.start..too_deep.span.end], "1");
}

#[test]
fn subquery_depth_is_limited() {
    let kinds: [&dyn Fn(usize) -> String; 8] = [
        &|levels| in_where(&nested_exists(levels, "1")),
        &|levels| in_where(&wrapped("1 IN (SELECT a FROM s WHERE ", ")", levels, "1")),
        &|levels| in_where(&nested_quantified(levels, "1")),
        &|levels| in_where(&wrapped("1 >= SOME (SELECT ", " FROM s)", levels, "1")),
        &|levels| in_where(&wrapped("(SELECT ", " FROM s)", levels, "1")),
        &|levels| nested_in_from(levels, "SELECT * FROM t"),
        &|levels| wrapped("SELECT * FROM t, (", ") x", levels, "SELECT * FROM t"),
        &|levels| {
            let joined = nested_in_from(levels - 1, "SELECT * FROM t");
            format!("SELECT * FROM t JOIN ({joined}) x ON 1 = 1")
        },
    ];
    for sql in kinds {
        assert_limit(16, SUBQUERIES_TOO_DEEP, sql);
    }

    let sql = in_where(&nested_exists(17, "1"));
    let too_deep = error(&sql);
    assert_eq!(&sql[too_deep.span.start..too_deep.span.end], "(");

    // A subquery reached through more nesting runs out of expression depth
    // first. Here each level is an IN list, an element, a subquery (which
    // takes two) and a select item: five levels of expression depth.
    assert_limit(12, TOO_DEEP, |levels| {
        in_where(&wrapped("1 IN ((SELECT ", " FROM s))", levels, "1"))
    });

    // A subquery in FROM does not pass through an expression, but it still
    // takes two levels of expression depth, like any subquery.
    assert_limit(31, TOO_DEEP, |depth| {
        let innermost = format!("SELECT {}1 FROM t", "NOT ".repeat(depth));
        nested_in_from(16, &innermost)
    });
}

#[test]
fn long_operator_chains_are_an_error_not_a_stack_overflow() {
    assert_limit(MAX_HEIGHT - 1, TOO_DEEP, |operators| {
        in_where(&chain(operators))
    });

    let sql = in_where(&chain(MAX_HEIGHT));
    let too_tall = error(&sql);
    assert_eq!(&sql[too_tall.span.start..too_tall.span.end], "+");
    assert_eq!(too_tall.span.end, sql.len() - " 1".len());

    // Height is counted across nesting, not per parenthesised group.
    let nested = format!("({}) * ({})", chain(100), chain(100));
    assert!(shape(&nested).starts_with("(Multiply (Add "));
    let nested = format!("({}) + {}", chain(100), chain(100));
    assert_eq!(error(&in_where(&nested)).message, TOO_DEEP);

    // A chain of IN operators grows like any other chain.
    assert_limit(MAX_HEIGHT - 1, TOO_DEEP, |count| {
        in_where(&format!("1{}", " IN (SELECT a FROM s)".repeat(count)))
    });
    assert_limit(MAX_HEIGHT - 1, TOO_DEEP, |count| {
        in_where(&format!("1{}", " IN (2, 3)".repeat(count)))
    });
    // A doubly parenthesised subquery is as tall as a singly parenthesised
    // one, in a chain and around a tall expression.
    assert_limit(MAX_HEIGHT - 1, TOO_DEEP, |count| {
        in_where(&format!("1{}", " IN ((SELECT a FROM s))".repeat(count)))
    });
    for (open, close) in [("(", ")"), ("((", "))")] {
        assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
            let tall = chain(operators);
            in_where(&format!("1 IN {open}SELECT {tall} FROM s{close}"))
        });
    }
    assert_limit(MAX_HEIGHT - 1, TOO_DEEP, |count| {
        in_where(&format!("1{}", " ISNULL".repeat(count)))
    });
    assert_limit(MAX_HEIGHT - 1, TOO_DEEP, |count| {
        in_where(&format!("1{}", " NOTNULL".repeat(count)))
    });
    assert_limit(MAX_HEIGHT - 1, TOO_DEEP, |count| {
        in_where(&format!("1{}", " IS NOT NULL".repeat(count)))
    });
    assert_limit(MAX_HEIGHT - 1, TOO_DEEP, |count| {
        in_where(&format!("1{}", " IS TRUE".repeat(count)))
    });
    assert_limit(MAX_HEIGHT - 1, TOO_DEEP, |count| {
        in_where(&format!("1{}", " LIKE 1".repeat(count)))
    });
    assert_limit(MAX_HEIGHT - 1, TOO_DEEP, |count| {
        in_where(&format!("1{}", " NOT REGEXP 1".repeat(count)))
    });
    assert_limit(MAX_HEIGHT - 1, TOO_DEEP, |count| {
        in_where(&format!("1{}", " BETWEEN 1 AND 1".repeat(count)))
    });
    assert_limit(MAX_HEIGHT - 1, TOO_DEEP, |count| {
        in_where(&format!("a{}", " COLLATE nocase".repeat(count)))
    });
    // A quantified comparison is one taller than its operand and its subquery, as an
    // `IN` of a subquery is.
    assert_limit(MAX_HEIGHT - 1, TOO_DEEP, |count| {
        in_where(&quantified_chain(count))
    });
    assert_limit(MAX_HEIGHT - 1, TOO_DEEP, |count| {
        in_where(&format!("a{}", " IN (SELECT b FROM s)".repeat(count)))
    });
    assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
        in_where(&format!("a < ALL (SELECT {} FROM s)", chain(operators)))
    });
    assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
        in_where(&format!("{} <> SOME (SELECT b FROM s)", chain(operators)))
    });
}

#[test]
fn lists_are_as_tall_as_their_tallest_element() {
    // Elements side by side do not add up.
    let side_by_side = format!("f({0}, {0}, {0})", chain(100));
    assert!(parse(&in_where(&side_by_side)).is_ok());
    let side_by_side = format!("1 IN ({0}, {0}, {0})", chain(100));
    assert!(parse(&in_where(&side_by_side)).is_ok());

    // The call or the IN is one taller than its tallest element.
    assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
        in_where(&format!("f(1, {}, 2)", chain(operators)))
    });
    assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
        in_where(&format!("1 IN (1, {}, 2)", chain(operators)))
    });
    assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
        in_where(&format!("{} IN (1, 2)", chain(operators)))
    });
    assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
        in_where(&format!("CAST({} AS TEXT)", chain(operators)))
    });
    // So is a row value, whichever element is the tallest, the `(` blamed.
    assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
        in_where(&format!("(1, {}, 2)", chain(operators)))
    });
    assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
        in_where(&format!("({}, 2)", chain(operators)))
    });
    assert_limit(MAX_HEIGHT - 3, TOO_DEEP, |operators| {
        in_where(&format!("(1, 2) = (1, {})", chain(operators)))
    });
    let sql = in_where(&format!("(1, {})", chain(MAX_HEIGHT - 1)));
    let too_tall = error(&sql);
    assert_eq!(
        too_tall.span,
        Span::new(sql.find('(').unwrap(), sql.find('(').unwrap() + 1)
    );
    // So is each of the three-part operators.
    assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
        in_where(&format!("a LIKE b ESCAPE {}", chain(operators)))
    });
    assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
        in_where(&format!("a BETWEEN {} AND 1", chain(operators)))
    });
    assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
        in_where(&format!("a BETWEEN 1 AND {}", chain(operators)))
    });
}

#[test]
fn height_is_counted_through_subqueries() {
    // A chain inside a subquery and a chain outside it add up.
    assert_limit(MAX_HEIGHT - 102, TOO_DEEP, |outside| {
        let subquery = format!("EXISTS (SELECT * FROM s WHERE {})", chain(100));
        in_where(&format!("{subquery}{}", " + 1".repeat(outside)))
    });

    // Every clause of a subquery counts, whichever kind of subquery it is.
    let clauses: [&dyn Fn(usize) -> String; 11] = [
        &|operators| format!("SELECT {} AS x FROM s", chain(operators)),
        &|operators| format!("SELECT * FROM s JOIN r ON {}", chain(operators)),
        &|operators| format!("SELECT * FROM s WHERE {}", chain(operators)),
        &|operators| format!("SELECT * FROM s GROUP BY {}", chain(operators)),
        &|operators| format!("SELECT * FROM s GROUP BY a HAVING {}", chain(operators)),
        &|operators| format!("SELECT * FROM s ORDER BY a, {} DESC", chain(operators)),
        &|operators| format!("SELECT * FROM s LIMIT {}", chain(operators)),
        &|operators| format!("SELECT * FROM s LIMIT 1 OFFSET {}", chain(operators)),
        &|operators| format!("SELECT {} FROM s UNION SELECT 1 FROM r", chain(operators)),
        &|operators| {
            format!(
                "SELECT 1 FROM r UNION ALL SELECT {} FROM s",
                chain(operators)
            )
        },
        &|operators| format!("SELECT * FROM (SELECT {} FROM r) s", chain(operators - 1)),
    ];
    for subquery in clauses {
        assert!(parse(&subquery(MAX_HEIGHT - 1)).is_ok());
        assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
            in_where(&format!("EXISTS ({})", subquery(operators)))
        });
        assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
            in_where(&format!("1 IN ({})", subquery(operators)))
        });
        assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
            in_where(&format!("1 > ALL ({})", subquery(operators)))
        });
        assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
            in_where(&format!("({})", subquery(operators)))
        });
        assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
            format!("SELECT * FROM ({}) x", subquery(operators))
        });
        assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
            format!("SELECT * FROM t CROSS JOIN ({}) x", subquery(operators))
        });
        assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
            format!("SELECT * FROM t, ({}) x", subquery(operators))
        });
    }
}

/// The deepest inputs the limits allow must be safe to parse and to walk on
/// the stack size the limits were measured against. Each case runs on its own
/// 1 MiB thread; an overflow aborts the test process.
#[test]
fn deepest_inputs_fit_on_a_1_mib_stack() {
    let nots = |count: usize| format!("{}1", "NOT ".repeat(count));
    let calls = |depth: usize, innermost: &str| wrapped("f(a, ", ")", depth, innermost);
    let cases = [
        // Expression depth alone, by each construct that nests.
        in_where(&parenthesised(62, &chain(MAX_HEIGHT - 1))),
        in_where(&nots(63)),
        in_where(&wrapped("CAST(", " AS REAL)", 62, &chain(MAX_HEIGHT - 63))),
        in_where(&wrapped("CAST(", " AS BLOB)", 62, "x'00ff'")),
        in_where(&calls(31, &chain(MAX_HEIGHT - 32))),
        in_where(&wrapped("1 IN (2, ", ")", 31, "1")),
        in_where(&wrapped("1 BETWEEN ", " AND 1", 63, "1")),
        in_where(&wrapped("a LIKE (", ") ESCAPE c", 31, "b")),
        in_where(&wrapped("a LIKE b ESCAPE (", ")", 31, "c")),
        in_where(&wrapped("a BETWEEN 1 AND (", ")", 31, "2")),
        in_where(&format!("a IS NOT {}", parenthesised(62, "NULL"))),
        // Height alone.
        in_where(&chain(MAX_HEIGHT - 1)),
        in_where(&format!("1{}", " IS NULL".repeat(MAX_HEIGHT - 1))),
        // A long AND chain is one wide level.
        in_where(&format!("a{}", " AND a".repeat(100_000))),
        // Lists nested as deeply as the expression depth allows, alternating
        // AND and OR so that they cannot merge.
        in_where(&format!(
            "{}a{}",
            "((".repeat(31),
            " AND b) OR c)".repeat(31)
        )),
        in_where(&wrapped("a AND (b OR (", "))", 15, "c AND d")),
        // Two lists to each parenthesis, as deep as the parentheses can go.
        in_where(&format!(
            "{}a{} AND c OR d",
            "(".repeat(62),
            " AND c OR d)".repeat(62)
        )),
        in_where(&format!("1{}", " NOTNULL".repeat(MAX_HEIGHT - 1))),
        in_where(&wrapped("1 IN ((SELECT ", " FROM s))", 12, "1")),
        in_where(&format!("1{}", " IS NOT FALSE".repeat(MAX_HEIGHT - 1))),
        // Every limit at once: subquery depth, then expression depth, then
        // a chain up to the height limit.
        in_where(&nested_exists(
            16,
            &parenthesised(14, &chain(MAX_HEIGHT - 17)),
        )),
        in_where(&nested_exists(16, &nots(15))),
        in_where(&nested_exists(16, &parenthesised(14, "x'00' = x'00'"))),
        // Quantified comparisons: nested through their subqueries' `WHERE`s and select
        // items, a chain of them to the height limit, and the tallest operand.
        in_where(&nested_quantified(
            16,
            &parenthesised(14, &chain(MAX_HEIGHT - 17)),
        )),
        in_where(&nested_quantified(16, &nots(15))),
        in_where(&wrapped("1 <= SOME (SELECT a, ", " FROM s)", 16, &nots(15))),
        in_where(&wrapped(
            "1 <> ALL (SELECT 1 FROM r UNION ALL SELECT a, ",
            " FROM s)",
            16,
            &nots(15),
        )),
        in_where(&quantified_chain(MAX_HEIGHT - 1)),
        in_where(&format!(
            "{} = ANY (SELECT b FROM s)",
            chain(MAX_HEIGHT - 2)
        )),
        // Row values: nested through their first elements and through their last, as
        // deep as the parser takes them; a comparison of rows of the tallest elements;
        // rows nested through a comparison in an element.
        in_where(&wrapped("(", ", 2)", 62, "1")),
        in_where(&wrapped("(1, ", ")", 31, "1")),
        in_where(&wrapped("(1, ", ", 2)", 31, &chain(MAX_HEIGHT - 33))),
        in_where(&format!("({0}, {0}) = ({0}, {0})", chain(MAX_HEIGHT - 3))),
        in_where(&wrapped("(1, ", ") = (1, 2)", 31, "1")),
        in_where(&format!(
            "(a, b) IN ({})",
            vec!["(1, 2)"; 10_000].join(", ")
        )),
        nested_in_from(
            15,
            &format!("SELECT * FROM t WHERE {}", nested_quantified(1, &nots(26))),
        ),
        // The same through list clauses, which cost the parser the most
        // stack per subquery.
        in_where(&wrapped(
            "EXISTS (SELECT * FROM s ORDER BY a, ",
            " DESC)",
            16,
            &nots(15),
        )),
        in_where(&wrapped("1 IN (SELECT a, ", " FROM s)", 16, &nots(15))),
        // The same with each subquery as the second SELECT of a UNION.
        in_where(&wrapped(
            "1 IN (SELECT 1 FROM r UNION ALL SELECT a, ",
            " FROM s)",
            16,
            &nots(15),
        )),
        // A long UNION chain is one wide level.
        format!("SELECT 1 FROM t{}", " UNION SELECT ? FROM t".repeat(10_000)),
        in_where(&wrapped(
            "(SELECT a FROM s LIMIT 1 OFFSET ",
            ")",
            16,
            &nots(15),
        )),
        in_where(&wrapped(
            "EXISTS (SELECT * FROM s GROUP BY a HAVING ",
            ")",
            16,
            &nots(15),
        )),
        in_where(&wrapped("(SELECT a, ", " FROM s)", 16, &calls(7, "1"))),
        // Subqueries in FROM take two levels of expression depth each, the
        // fewest of any subquery, which leaves the most for the innermost
        // query.
        nested_in_from(16, &format!("SELECT {} FROM t", nots(31))),
        nested_in_from(16, "SELECT x'00ff' FROM t"),
        // Quoted names, in the largest variant and in each nest.
        in_where(&quoted_chain(MAX_HEIGHT - 1)),
        in_where(&wrapped(
            "\"f\"(\"a\", ",
            ")",
            31,
            &quoted_chain(MAX_HEIGHT - 32),
        )),
        wrapped("SELECT * FROM (", ") \"x y\"", 16, "SELECT * FROM t"),
        in_where(&nested_exists(
            16,
            &parenthesised(14, &quoted_chain(MAX_HEIGHT - 17)),
        )),
        nested_in_from(
            16,
            &format!("SELECT {} FROM t", wrapped("CAST(", " AS TEXT)", 31, "1.5")),
        ),
        nested_in_from(16, &format!("SELECT {} FROM t", calls(15, "1"))),
        nested_in_from(
            16,
            &format!("SELECT {} FROM t", wrapped("1 BETWEEN ", " AND 1", 31, "1")),
        ),
        // The same with each subquery after a comma and a join.
        wrapped(
            "SELECT * FROM t, r CROSS JOIN (",
            ") x",
            16,
            &format!("SELECT {} FROM t", nots(31)),
        ),
        nested_in_from(
            8,
            &format!(
                "SELECT {} FROM t",
                wrapped("(SELECT a, ", " FROM s)", 8, &calls(11, "1"))
            ),
        ),
        // Subqueries in FROM again, over qualified tables: at the bottom,
        // and beside the subquery at every level.
        nested_in_from(16, &format!("SELECT {} FROM s.t", nots(31))),
        nested_in_from(
            16,
            &format!(
                "SELECT {} FROM \"my schema\".\"my table\" AS x",
                wrapped("CAST(", " AS TEXT)", 31, "1.5")
            ),
        ),
        nested_in_from(16, &format!("SELECT {} FROM s.t u", calls(15, "1"))),
        wrapped(
            "SELECT * FROM s.t, s.r CROSS JOIN (",
            ") x",
            16,
            &format!("SELECT {} FROM s.t", nots(31)),
        ),
        wrapped(
            "SELECT * FROM s.t AS a JOIN (",
            ") x ON a.id = x.id",
            16,
            &format!(
                "SELECT {} FROM s.t",
                wrapped("CAST(", " AS TEXT)", 31, "1.5")
            ),
        ),
    ];
    // Each case gets its own 1 MiB thread. They run side by side because
    // pretty-printing a tall tree is slow in a debug build.
    let spawn = |sql: String| {
        let walk = move || {
            let statement = match parse(&sql) {
                Ok(statement) => statement,
                Err(error) => panic!("should be within the limits: {error}\n{sql}"),
            };
            let copy = statement.clone();
            assert_eq!(copy, statement);
            assert!(!format!("{statement:?}").is_empty());
            assert!(!format!("{statement:#?}").is_empty());
        };
        let thread = std::thread::Builder::new().stack_size(1 << 20).spawn(walk);
        thread.unwrap()
    };
    // The deepest conditions again inside schema statements, whose frames sit
    // under the expression's: a column's `CHECK`, a table's `CHECK`, a
    // `DEFAULT (...)`, an index's `WHERE`, and the `CHECK` and `DEFAULT (...)`
    // of a column added by `ALTER TABLE`. And inside data statements: a
    // `SET`, the `WHERE`, `ORDER BY`, `LIMIT` and `OFFSET` of an `UPDATE`
    // and of a `DELETE`, and a row of `VALUES`. Each wrapper gives the
    // expression the levels a `WHERE` of a query gives it.
    let deepest = [
        parenthesised(62, &chain(MAX_HEIGHT - 1)),
        nots(63),
        calls(31, &chain(MAX_HEIGHT - 32)),
        nested_exists(16, &parenthesised(14, &chain(MAX_HEIGHT - 17))),
        nested_exists(16, &nots(15)),
        nested_quantified(16, &nots(15)),
        quantified_chain(MAX_HEIGHT - 1),
        wrapped("(", ", 2)", 62, "1"),
        wrapped("(1, ", ")", 31, "1"),
        format!("({0}, 1) = (1, {0})", chain(MAX_HEIGHT - 3)),
        wrapped("1 IN (SELECT a, ", " FROM s)", 16, &nots(15)),
        wrapped("1 > ALL (SELECT a, ", " FROM s)", 16, &nots(15)),
        wrapped("(SELECT a, ", " FROM s)", 16, &calls(7, "1")),
        // A scalar subquery holding subqueries in FROM, sixteen in all.
        format!(
            "({})",
            nested_in_from(
                15,
                &format!("SELECT {} FROM t", wrapped("CAST(", " AS TEXT)", 30, "1.5"))
            )
        ),
        quoted_chain(MAX_HEIGHT - 1),
    ];
    let wrapped_cases = deepest.iter().flat_map(|condition| {
        let wrappers = SCHEMA_WRAPPERS.iter().chain(&DATA_WRAPPERS);
        wrappers.map(move |wrap| wrap(condition))
    });
    // Every query again as the query of a view, where two more frames
    // (`parse_create`, `parse_create_view`) sit above it, as the query of an
    // `INSERT`, where one more (`parse_insert`) does, and under `EXPLAIN` and
    // `EXPLAIN ESTIMATE`, whose flags `parse_statement` holds.
    let held: Vec<_> = cases
        .iter()
        .flat_map(|query| {
            [
                format!("CREATE VIEW v AS {query}"),
                format!("INSERT INTO t (a) {query}"),
                format!("EXPLAIN {query}"),
                format!("EXPLAIN ESTIMATE {query}"),
            ]
        })
        .collect();
    let threads: Vec<_> = cases
        .into_iter()
        .chain(held)
        .chain(wrapped_cases)
        .map(spawn)
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
}

#[test]
fn error_display_includes_the_position() {
    assert_eq!(
        error("SELECT a FROM t u garbage").to_string(),
        "expected end of input, found `garbage` at byte 18"
    );
}

// Schema statements.

/// The words the schema statements reserve.
const SCHEMA_WORDS: [&str; 17] = [
    "create",
    "table",
    "index",
    "drop",
    "alter",
    "add",
    "primary",
    "unique",
    "check",
    "foreign",
    "references",
    "constraint",
    "default",
    "to",
    "set",
    "delete",
    "update",
];

/// The words the schema statements give a meaning in one position only,
/// which stay names everywhere else.
const CONTEXTUAL_WORDS: [&str; 9] = [
    "key", "if", "column", "rename", "no", "action", "cascade", "restrict", "view",
];

#[test]
fn drop_statements() {
    assert_statements(&[
        ("DROP TABLE t", "DropTable t"),
        ("DROP TABLE IF EXISTS t", "DropTable IfExists t"),
        ("drop table if exists s.t;", "DropTable IfExists s.t"),
        ("DrOp TaBlE iF eXiStS t", "DropTable IfExists t"),
        (
            "DROP TABLE \"my schema\".\"my table\"",
            "DropTable \"my schema\".\"my table\"",
        ),
        ("DROP TABLE \"if\"", "DropTable \"if\""),
        ("DROP TABLE IF EXISTS if", "DropTable IfExists if"),
        ("DROP TABLE key", "DropTable key"),
        (
            "DROP TABLE \"table\".\"index\"",
            "DropTable \"table\".\"index\"",
        ),
        ("DROP INDEX i", "DropIndex i"),
        ("DROP INDEX IF EXISTS s.i;", "DropIndex IfExists s.i"),
        ("DROP INDEX \"if\"", "DropIndex \"if\""),
        ("DROP INDEX column", "DropIndex column"),
    ]);

    // The spans of the two names, read from the tree.
    let sql = "DROP TABLE s . \"t\"";
    let Statement::DropTable(drop) = statement(sql) else {
        panic!("expected DROP TABLE");
    };
    let schema = drop.name.schema.expect("the name has a schema");
    assert_eq!(&sql[schema.span.start..schema.span.end], "s");
    assert_eq!(
        &sql[drop.name.name.span.start..drop.name.name.span.end],
        "\"t\""
    );
    assert!(drop.name.name.quoted && !schema.quoted);
}

#[test]
fn drop_errors() {
    assert_errors(&[
        (
            "DROP",
            "expected `TABLE`, `INDEX` or `VIEW`, found end of input",
            "",
        ),
        (
            "DROP t",
            "expected `TABLE`, `INDEX` or `VIEW`, found `t`",
            "t",
        ),
        (
            "DROP TABLE",
            "expected a table name, found end of input",
            "",
        ),
        (
            "DROP INDEX",
            "expected an index name, found end of input",
            "",
        ),
        (
            "DROP TABLE 't'",
            "expected a table name, found `'t'`",
            "'t'",
        ),
        (
            "DROP TABLE table",
            "expected a table name, found `table`",
            "table",
        ),
        // `IF` is always the word where it can stand, so a bare `if` there
        // is not a name.
        ("DROP TABLE if", "expected `EXISTS`, found end of input", ""),
        ("DROP INDEX if", "expected `EXISTS`, found end of input", ""),
        ("DROP TABLE IF t", "expected `EXISTS`, found `t`", "t"),
        (
            "DROP TABLE IF NOT EXISTS t",
            "expected `EXISTS`, found `NOT`",
            "NOT",
        ),
        // Quoted, it is a name.
        (
            "DROP TABLE \"if\" EXISTS t",
            "expected end of input, found `EXISTS`",
            "EXISTS",
        ),
        (
            "DROP TABLE IF EXISTS",
            "expected a table name, found end of input",
            "",
        ),
        (
            "DROP TABLE s.",
            "expected a table name, found end of input",
            "",
        ),
        ("DROP TABLE a.b.c", "expected end of input, found `.`", "."),
        ("DROP TABLE t, u", "expected end of input, found `,`", ","),
        (
            "DROP TABLE t; DROP TABLE u",
            "expected end of input, found `DROP`",
            "DROP",
        ),
        (
            "DROP TABLE t CASCADE",
            "expected end of input, found `CASCADE`",
            "CASCADE",
        ),
    ]);
}

/// Each reserved word is refused bare in every position a name can stand in
/// a query, and is a name quoted.
#[test]
fn schema_words_are_reserved() {
    assert_reserved(&SCHEMA_WORDS);
}

/// Checks that each of `words`, given in lower case, is refused bare in every
/// position a name can stand in a query, in either case, and is a name
/// quoted.
fn assert_reserved(words: &[&str]) {
    for &lower in words {
        for word in [lower.to_string(), lower.to_uppercase()] {
            let word = word.as_str();
            let expression = format!("expected an expression, found `{word}`");
            let cases = [
                (format!("SELECT {word} FROM t"), expression.clone()),
                (format!("SELECT {word}(1) FROM t"), expression.clone()),
                (format!("SELECT * FROM t WHERE {word} = 1"), expression),
                (
                    format!("SELECT t.{word} FROM t"),
                    format!("expected a column name, found `{word}`"),
                ),
                (
                    format!("SELECT a AS {word} FROM t"),
                    format!("expected a column alias, found `{word}`"),
                ),
                (
                    format!("SELECT a {word} FROM t"),
                    format!("expected `FROM`, found `{word}`"),
                ),
                (
                    format!("SELECT * FROM {word}"),
                    format!("expected a table name, found `{word}`"),
                ),
                (
                    format!("SELECT * FROM t AS {word}"),
                    format!("expected a table alias, found `{word}`"),
                ),
                (
                    format!("SELECT * FROM t {word}"),
                    format!("expected end of input, found `{word}`"),
                ),
            ];
            for (sql, message) in &cases {
                assert_errors(&[(sql, message, word)]);
            }
        }

        let sql = format!(
            "SELECT \"{lower}\".\"{lower}\" AS \"{lower}\", \"{lower}\"(1) \"{lower}\" \
             FROM \"{lower}\" \"{lower}\""
        );
        let select = select(&sql);
        let quoted = format!("\"{lower}\"");
        assert_eq!(
            render_projection(&select),
            [
                format!("{quoted}.{quoted} AS {quoted}"),
                format!("{quoted}(1) AS {quoted}")
            ]
        );
        assert_eq!(
            render_from_item(only_item(&select)),
            format!("{quoted} AS {quoted}")
        );
    }
}

/// The contextual words are names, bare, everywhere in a query.
#[test]
fn contextual_words_are_names_in_queries() {
    for word in CONTEXTUAL_WORDS {
        let sql = format!(
            "SELECT {word}, {word}.{word} AS {word}, {word}({word}) {word} \
             FROM {word} {word} JOIN {word} AS {word} ON {word} = 1 \
             WHERE {word} IS NULL ORDER BY {word} LIMIT {word}"
        );
        let query = query(&sql);
        assert_eq!(
            render_projection(&query.select),
            [
                word.to_string(),
                format!("{word}.{word} AS {word}"),
                format!("{word}({word}) AS {word}"),
            ]
        );
        assert_eq!(
            render_from_item(only_item(&query.select)),
            format!("{word} AS {word} Inner {word} AS {word} ON (Eq {word} 1)")
        );
        let selection = query.select.selection.as_ref().unwrap();
        assert_eq!(render(selection), format!("(IsNull {word})"));
    }
}

#[test]
fn create_table() {
    assert_statements(&[
        ("CREATE TABLE t (a INTEGER)", "CreateTable t (a Integer)"),
        (
            "create table if not exists s.t (a integer, b real, c text, d blob, e boolean);",
            "CreateTable IfNotExists s.t (a Integer, b Real, c Text, d Blob, e Boolean)",
        ),
        (
            "CREATE TABLE \"my schema\".\"my table\" (\"my col\" TEXT, \"PRIMARY\" INTEGER)",
            "CreateTable \"my schema\".\"my table\" (\"my col\" Text, \"PRIMARY\" Integer)",
        ),
        (
            "CREATE TABLE \"if\" (a INTEGER)",
            "CreateTable \"if\" (a Integer)",
        ),
        // After `IF NOT EXISTS` a name is looked for, and a bare `if` is one.
        (
            "CREATE TABLE IF NOT EXISTS if (a INTEGER)",
            "CreateTable IfNotExists if (a Integer)",
        ),
        // Each column constraint alone, then named.
        (
            "CREATE TABLE t (a INTEGER NOT NULL)",
            "CreateTable t (a Integer NotNull)",
        ),
        (
            "CREATE TABLE t (a INTEGER PRIMARY KEY)",
            "CreateTable t (a Integer PrimaryKey)",
        ),
        (
            "CREATE TABLE t (a INTEGER UNIQUE)",
            "CreateTable t (a Integer Unique)",
        ),
        (
            "CREATE TABLE t (a INTEGER CHECK (a > 0))",
            "CreateTable t (a Integer Check((Gt a 0)))",
        ),
        (
            "CREATE TABLE t (a INTEGER DEFAULT 0)",
            "CreateTable t (a Integer Default(0))",
        ),
        (
            "CREATE TABLE t (a TEXT COLLATE nocase)",
            "CreateTable t (a Text Collate(nocase))",
        ),
        (
            "CREATE TABLE t (a TEXT COLLATE \"my collation\")",
            "CreateTable t (a Text Collate(\"my collation\"))",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES r)",
            "CreateTable t (a Integer References(r))",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES r (b))",
            "CreateTable t (a Integer References(r(b)))",
        ),
        (
            "CREATE TABLE t (a INTEGER CONSTRAINT c NOT NULL)",
            "CreateTable t (a Integer c:NotNull)",
        ),
        (
            "CREATE TABLE t (a INTEGER CONSTRAINT c PRIMARY KEY)",
            "CreateTable t (a Integer c:PrimaryKey)",
        ),
        (
            "CREATE TABLE t (a INTEGER CONSTRAINT c UNIQUE)",
            "CreateTable t (a Integer c:Unique)",
        ),
        (
            "CREATE TABLE t (a INTEGER CONSTRAINT c CHECK (a))",
            "CreateTable t (a Integer c:Check(a))",
        ),
        (
            "CREATE TABLE t (a INTEGER CONSTRAINT c DEFAULT 0)",
            "CreateTable t (a Integer c:Default(0))",
        ),
        (
            "CREATE TABLE t (a TEXT CONSTRAINT c COLLATE nocase)",
            "CreateTable t (a Text c:Collate(nocase))",
        ),
        (
            "CREATE TABLE t (a INTEGER CONSTRAINT \"my fk\" REFERENCES r)",
            "CreateTable t (a Integer \"my fk\":References(r))",
        ),
        // All of them, in two orders.
        (
            "CREATE TABLE t (a INTEGER NOT NULL PRIMARY KEY UNIQUE CHECK (a > 0) DEFAULT 1 \
             COLLATE binary REFERENCES r (b))",
            "CreateTable t (a Integer NotNull PrimaryKey Unique Check((Gt a 0)) Default(1) \
             Collate(binary) References(r(b)))",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES r (b) COLLATE binary DEFAULT 1 \
             CHECK (a > 0) UNIQUE PRIMARY KEY NOT NULL)",
            "CreateTable t (a Integer References(r(b)) Collate(binary) Default(1) \
             Check((Gt a 0)) Unique PrimaryKey NotNull)",
        ),
        // Nothing is checked across the statement.
        (
            "CREATE TABLE t (a INTEGER NOT NULL NOT NULL PRIMARY KEY, a TEXT PRIMARY KEY, \
             PRIMARY KEY (z), PRIMARY KEY (z))",
            "CreateTable t (a Integer NotNull NotNull PrimaryKey, a Text PrimaryKey \
             | PrimaryKey(z), PrimaryKey(z))",
        ),
        // Each table constraint, with one column and several.
        (
            "CREATE TABLE t (a INTEGER, PRIMARY KEY (a))",
            "CreateTable t (a Integer | PrimaryKey(a))",
        ),
        (
            "CREATE TABLE t (a INTEGER, b TEXT, PRIMARY KEY (a ASC, b COLLATE nocase DESC))",
            "CreateTable t (a Integer, b Text | PrimaryKey(a, b Collate nocase Desc))",
        ),
        (
            "CREATE TABLE t (a INTEGER, UNIQUE (a))",
            "CreateTable t (a Integer | Unique(a))",
        ),
        (
            "CREATE TABLE t (a INTEGER, UNIQUE (a DESC, b COLLATE \"c\", c ASC))",
            "CreateTable t (a Integer | Unique(a Desc, b Collate \"c\", c))",
        ),
        (
            "CREATE TABLE t (a INTEGER, CHECK (a > 0 AND a < 10))",
            "CreateTable t (a Integer | Check((And (Gt a 0) (Lt a 10))))",
        ),
        (
            "CREATE TABLE t (a INTEGER, FOREIGN KEY (a) REFERENCES r)",
            "CreateTable t (a Integer | ForeignKey(a) References(r))",
        ),
        (
            "CREATE TABLE t (a INTEGER, b INTEGER, FOREIGN KEY (a, b) REFERENCES r (x, y))",
            "CreateTable t (a Integer, b Integer | ForeignKey(a, b) References(r(x, y)))",
        ),
        (
            "CREATE TABLE t (a INTEGER, CONSTRAINT pk PRIMARY KEY (a), CONSTRAINT u UNIQUE (a), \
             CONSTRAINT c CHECK (a), CONSTRAINT \"f k\" FOREIGN KEY (a) REFERENCES r)",
            "CreateTable t (a Integer | pk:PrimaryKey(a), u:Unique(a), c:Check(a), \
             \"f k\":ForeignKey(a) References(r))",
        ),
        // A `CHECK` holds any expression; what it may hold is not the
        // parser's to say. A subquery takes parentheses of its own.
        (
            "CREATE TABLE t (a INTEGER CHECK (a IN (SELECT b FROM s) AND ? AND s.c), \
             CHECK ((SELECT 1 FROM s)))",
            "CreateTable t (a Integer Check((And (In a [s]) ? s.c)) | Check((Subquery [s])))",
        ),
    ]);
}

#[test]
fn create_table_errors() {
    let types = "expected `INTEGER`, `REAL`, `TEXT`, `BLOB` or `BOOLEAN`";
    let after_column = "expected a column constraint, `,` or `)`";
    assert_errors(&[
        (
            "CREATE",
            "expected `TABLE`, `UNIQUE`, `INDEX` or `VIEW`, found end of input",
            "",
        ),
        (
            "CREATE TEMP TABLE t (a INTEGER)",
            "expected `TABLE`, `UNIQUE`, `INDEX` or `VIEW`, found `TEMP`",
            "TEMP",
        ),
        ("CREATE TABLE t", "expected `(`, found end of input", ""),
        (
            "CREATE TABLE t AS SELECT * FROM s",
            "expected `(`, found `AS`",
            "AS",
        ),
        (
            "CREATE TABLE s.t.u (a INTEGER)",
            "expected `(`, found `.`",
            ".",
        ),
        // `IF` is always the word after `CREATE TABLE`.
        (
            "CREATE TABLE if (a INTEGER)",
            "expected `NOT`, found `(`",
            "(",
        ),
        (
            "CREATE TABLE IF EXISTS t (a INTEGER)",
            "expected `NOT`, found `EXISTS`",
            "EXISTS",
        ),
        (
            "CREATE TABLE IF NOT t (a INTEGER)",
            "expected `EXISTS`, found `t`",
            "t",
        ),
        // Lists: at least one element, no trailing comma, columns first.
        (
            "CREATE TABLE t ()",
            "expected a column name, found `)`",
            ")",
        ),
        (
            "CREATE TABLE t (a INTEGER,)",
            "expected a column or a table constraint, found `)`",
            ")",
        ),
        (
            "CREATE TABLE t (PRIMARY KEY (a))",
            "expected a column name, found `PRIMARY`",
            "PRIMARY",
        ),
        (
            "CREATE TABLE t (a INTEGER, PRIMARY KEY (a), b INTEGER)",
            "expected a table constraint, found `b`",
            "b",
        ),
        (
            "CREATE TABLE t (a INTEGER, CHECK (a), \"b\" INTEGER)",
            "expected a table constraint, found `\"b\"`",
            "\"b\"",
        ),
        (
            "CREATE TABLE t (a INTEGER, PRIMARY KEY (a),)",
            "expected a table constraint, found `)`",
            ")",
        ),
        (
            "CREATE TABLE t (a INTEGER, PRIMARY KEY (a) UNIQUE (a))",
            "expected `,` or `)`, found `UNIQUE`",
            "UNIQUE",
        ),
        (
            "CREATE TABLE t (a INTEGER, table INTEGER)",
            "expected a column or a table constraint, found `table`",
            "table",
        ),
        (
            "CREATE TABLE t (default INTEGER)",
            "expected a column name, found `default`",
            "default",
        ),
        (
            "CREATE TABLE t (a INTEGER",
            &format!("{after_column}, found end of input"),
            "",
        ),
        (
            "CREATE TABLE t (a INTEGER, CHECK (a)",
            "expected `,` or `)`, found end of input",
            "",
        ),
        (
            "CREATE TABLE t (a INTEGER) WITHOUT ROWID",
            "expected end of input, found `WITHOUT`",
            "WITHOUT",
        ),
        (
            "CREATE TABLE t (a INTEGER) STRICT",
            "expected end of input, found `STRICT`",
            "STRICT",
        ),
        (
            "CREATE TABLE t (a INTEGER); CREATE TABLE u (a INTEGER)",
            "expected end of input, found `CREATE`",
            "CREATE",
        ),
        // A type is one of the five, and is required.
        ("CREATE TABLE t (a)", &format!("{types}, found `)`"), ")"),
        (
            "CREATE TABLE t (a, b INTEGER)",
            &format!("{types}, found `,`"),
            ",",
        ),
        (
            "CREATE TABLE t (a NOT NULL)",
            &format!("{types}, found `NOT`"),
            "NOT",
        ),
        (
            "CREATE TABLE t (a INT)",
            &format!("{types}, found `INT`"),
            "INT",
        ),
        (
            "CREATE TABLE t (a VARCHAR(10))",
            &format!("{types}, found `VARCHAR`"),
            "VARCHAR",
        ),
        (
            "CREATE TABLE t (a \"INTEGER\")",
            &format!("{types}, found `\"INTEGER\"`"),
            "\"INTEGER\"",
        ),
        (
            "CREATE TABLE t (a INTEGER(10))",
            &format!("{after_column}, found `(`"),
            "(",
        ),
        (
            "CREATE TABLE t (a UNSIGNED INTEGER)",
            &format!("{types}, found `UNSIGNED`"),
            "UNSIGNED",
        ),
        // SQLite takes `INTEGER KEY` as a type of two words.
        (
            "CREATE TABLE t (a INTEGER KEY)",
            &format!("{after_column}, found `KEY`"),
            "KEY",
        ),
        (
            "CREATE TABLE t (a INTEGER DEFERRABLE)",
            &format!("{after_column}, found `DEFERRABLE`"),
            "DEFERRABLE",
        ),
        (
            "CREATE TABLE t (a INTEGER NOT DEFERRABLE)",
            "expected `NULL`, found `DEFERRABLE`",
            "DEFERRABLE",
        ),
        // Column constraints.
        (
            "CREATE TABLE t (a INTEGER NOT)",
            "expected `NULL`, found `)`",
            ")",
        ),
        (
            "CREATE TABLE t (a INTEGER NULL)",
            &format!("{after_column}, found `NULL`"),
            "NULL",
        ),
        (
            "CREATE TABLE t (a INTEGER NOTNULL)",
            &format!("{after_column}, found `NOTNULL`"),
            "NOTNULL",
        ),
        (
            "CREATE TABLE t (a INTEGER PRIMARY)",
            "expected `KEY`, found `)`",
            ")",
        ),
        (
            "CREATE TABLE t (a INTEGER PRIMARY \"key\")",
            "expected `KEY`, found `\"key\"`",
            "\"key\"",
        ),
        (
            "CREATE TABLE t (a INTEGER PRIMARY KEY ASC)",
            &format!("{after_column}, found `ASC`"),
            "ASC",
        ),
        (
            "CREATE TABLE t (a INTEGER PRIMARY KEY DESC)",
            &format!("{after_column}, found `DESC`"),
            "DESC",
        ),
        (
            "CREATE TABLE t (a INTEGER PRIMARY KEY AUTOINCREMENT)",
            &format!("{after_column}, found `AUTOINCREMENT`"),
            "AUTOINCREMENT",
        ),
        (
            "CREATE TABLE t (a INTEGER PRIMARY KEY (a))",
            &format!("{after_column}, found `(`"),
            "(",
        ),
        (
            "CREATE TABLE t (a INTEGER GENERATED ALWAYS AS (1))",
            &format!("{after_column}, found `GENERATED`"),
            "GENERATED",
        ),
        (
            "CREATE TABLE t (a INTEGER AS (1))",
            &format!("{after_column}, found `AS`"),
            "AS",
        ),
        (
            "CREATE TABLE t (a INTEGER CONSTRAINT)",
            "expected a constraint name, found `)`",
            ")",
        ),
        (
            "CREATE TABLE t (a INTEGER CONSTRAINT c)",
            "expected a column constraint, found `)`",
            ")",
        ),
        (
            "CREATE TABLE t (a INTEGER CONSTRAINT c, b INTEGER)",
            "expected a column constraint, found `,`",
            ",",
        ),
        (
            "CREATE TABLE t (a INTEGER CONSTRAINT 'c' NOT NULL)",
            "expected a constraint name, found `'c'`",
            "'c'",
        ),
        (
            "CREATE TABLE t (a INTEGER CHECK a > 0)",
            "expected `(`, found `a`",
            "a",
        ),
        (
            "CREATE TABLE t (a INTEGER CHECK (a > 0)",
            &format!("{after_column}, found end of input"),
            "",
        ),
        (
            "CREATE TABLE t (a INTEGER CHECK (SELECT 1 FROM s))",
            "expected an expression, found `SELECT`",
            "SELECT",
        ),
        (
            "CREATE TABLE t (a INTEGER CHECK ()",
            "expected an expression, found `)`",
            ")",
        ),
        (
            "CREATE TABLE t (a INTEGER COLLATE 'nocase')",
            "expected a collation name, found `'nocase'`",
            "'nocase'",
        ),
        (
            "CREATE TABLE t (a INTEGER COLLATE)",
            "expected a collation name, found `)`",
            ")",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES)",
            "expected a table name, found `)`",
            ")",
        ),
        // Table constraints.
        (
            "CREATE TABLE t (a INTEGER, CONSTRAINT c)",
            "expected a table constraint, found `)`",
            ")",
        ),
        (
            "CREATE TABLE t (a INTEGER, CONSTRAINT c NOT NULL)",
            "expected a table constraint, found `NOT`",
            "NOT",
        ),
        (
            "CREATE TABLE t (a INTEGER, PRIMARY (a))",
            "expected `KEY`, found `(`",
            "(",
        ),
        (
            "CREATE TABLE t (a INTEGER, PRIMARY KEY a)",
            "expected `(`, found `a`",
            "a",
        ),
        (
            "CREATE TABLE t (a INTEGER, PRIMARY KEY ()",
            "expected a column name, found `)`",
            ")",
        ),
        (
            "CREATE TABLE t (a INTEGER, PRIMARY KEY (a,)",
            "expected a column name, found `)`",
            ")",
        ),
        (
            "CREATE TABLE t (a INTEGER, PRIMARY KEY (a + 1))",
            "expected `,` or `)`, found `+`",
            "+",
        ),
        (
            "CREATE TABLE t (a INTEGER, UNIQUE a)",
            "expected `(`, found `a`",
            "a",
        ),
        (
            "CREATE TABLE t (a INTEGER, UNIQUE (a COLLATE)",
            "expected a collation name, found `)`",
            ")",
        ),
        (
            "CREATE TABLE t (a INTEGER, UNIQUE (a DESC ASC))",
            "expected `,` or `)`, found `ASC`",
            "ASC",
        ),
        (
            "CREATE TABLE t (a INTEGER, UNIQUE ('a'))",
            "expected a column name, found `'a'`",
            "'a'",
        ),
        (
            "CREATE TABLE t (a INTEGER, PRIMARY KEY ((a)))",
            "expected a column name, found `(`",
            "(",
        ),
        (
            "CREATE TABLE t (a INTEGER, PRIMARY KEY (a AUTOINCREMENT))",
            "expected `,` or `)`, found `AUTOINCREMENT`",
            "AUTOINCREMENT",
        ),
        (
            "CREATE TABLE t (a INTEGER, b TEXT, PRIMARY KEY (a, b NULLS LAST))",
            "expected `,` or `)`, found `NULLS`",
            "NULLS",
        ),
        (
            "CREATE TABLE t (a INTEGER, CHECK a)",
            "expected `(`, found `a`",
            "a",
        ),
    ]);

    // No conflict clause. (`ON` is in `CONFLICT` too, so the span is given.)
    for (sql, message) in [
        (
            "CREATE TABLE t (a INTEGER UNIQUE ON CONFLICT REPLACE)",
            format!("{after_column}, found `ON`"),
        ),
        (
            "CREATE TABLE t (a INTEGER NOT NULL ON CONFLICT ABORT)",
            format!("{after_column}, found `ON`"),
        ),
        (
            "CREATE TABLE t (a INTEGER, PRIMARY KEY (a) ON CONFLICT FAIL)",
            "expected `,` or `)`, found `ON`".to_string(),
        ),
    ] {
        let on = sql.find(" ON ").unwrap() + 1;
        assert_errors_at(&[(sql, &message, Span::new(on, on + 2))]);
    }
}

/// Each value a `DEFAULT` takes, as the tree holds it.
#[test]
fn defaults() {
    for (value, expected) in [
        ("NULL", "NULL"),
        ("TRUE", "TRUE"),
        ("false", "FALSE"),
        ("5", "5"),
        ("1.5", "1.5"),
        ("1e3", "1000.0"),
        ("'a'", "'a'"),
        ("''", "''"),
        ("x'01ff'", "x'01ff'"),
        ("x''", "x''"),
        ("-5", "(Negate 5)"),
        ("- 5", "(Negate 5)"),
        ("-1.5", "(Negate 1.5)"),
        ("-1e-3", "(Negate 0.001)"),
        ("-9223372036854775808", "-9223372036854775808"),
        ("9223372036854775807", "9223372036854775807"),
        ("(1 + 1)", "(Add 1 1)"),
        ("(abs(-1))", "abs((Negate 1))"),
        ("(b)", "b"),
        ("(?)", "?"),
        ("('a' COLLATE nocase)", "(Collate 'a' nocase)"),
        ("((SELECT 1 FROM s))", "(Subquery [s])"),
        ("(-(5))", "(Negate 5)"),
    ] {
        let sql = format!("CREATE TABLE t (a INTEGER DEFAULT {value})");
        assert_eq!(
            render_statement(&statement(&sql)),
            format!("CreateTable t (a Integer Default({expected}))"),
            "for `{sql}`"
        );
    }

    // What follows a default is the column's, not the default's.
    assert_statements(&[
        (
            "CREATE TABLE t (a TEXT DEFAULT 'a' COLLATE nocase NOT NULL)",
            "CreateTable t (a Text Default('a') Collate(nocase) NotNull)",
        ),
        (
            "CREATE TABLE t (a INTEGER DEFAULT -5 NOT NULL, b INTEGER DEFAULT 1)",
            "CreateTable t (a Integer Default((Negate 5)) NotNull, b Integer Default(1))",
        ),
        (
            "CREATE TABLE t (a INTEGER DEFAULT -9223372036854775808 COLLATE c)",
            "CreateTable t (a Integer Default(-9223372036854775808) Collate(c))",
        ),
        (
            "CREATE TABLE t (a INTEGER DEFAULT NULL CHECK (a > 0) DEFAULT TRUE)",
            "CreateTable t (a Integer Default(NULL) Check((Gt a 0)) Default(TRUE))",
        ),
    ]);
}

#[test]
fn default_errors() {
    let not_a_default = "expected a literal, a signed number or `(`";
    let after_column = "expected a column constraint, `,` or `)`";
    for (value, message, found) in [
        ("1 + 1", format!("{after_column}, found `+`"), "+"),
        ("1 IS NULL", format!("{after_column}, found `IS`"), "IS"),
        ("abs(1)", format!("{not_a_default}, found `abs`"), "abs"),
        ("b", format!("{not_a_default}, found `b`"), "b"),
        ("\"b\"", format!("{not_a_default}, found `\"b\"`"), "\"b\""),
        ("?", format!("{not_a_default}, found `?`"), "?"),
        ("+5", format!("{not_a_default}, found `+`"), "+"),
        (
            "CURRENT_TIMESTAMP",
            format!("{not_a_default}, found `CURRENT_TIMESTAMP`"),
            "CURRENT_TIMESTAMP",
        ),
        ("NOT 1", format!("{not_a_default}, found `NOT`"), "NOT"),
        (
            "CAST(1 AS TEXT)",
            format!("{not_a_default}, found `CAST`"),
            "CAST",
        ),
        (
            "EXISTS (SELECT 1 FROM s)",
            format!("{not_a_default}, found `EXISTS`"),
            "EXISTS",
        ),
        ("", format!("{not_a_default}, found `)`"), ")"),
        ("-b", "expected a number, found `b`".to_string(), "b"),
        ("-'a'", "expected a number, found `'a'`".to_string(), "'a'"),
        (
            "-x'01'",
            "expected a number, found `x'01'`".to_string(),
            "x'01'",
        ),
        (
            "-TRUE",
            "expected a number, found `TRUE`".to_string(),
            "TRUE",
        ),
        (
            "-NULL",
            "expected a number, found `NULL`".to_string(),
            "NULL",
        ),
        ("-(5)", "expected a number, found `(`".to_string(), "("),
        ("- -5", "expected a number, found `-`".to_string(), "-"),
        ("-", "expected a number, found `)`".to_string(), ")"),
        (
            "9223372036854775808",
            "integer literal `9223372036854775808` is out of range".to_string(),
            "9223372036854775808",
        ),
        (
            "(SELECT 1 FROM s)",
            "expected an expression, found `SELECT`".to_string(),
            "SELECT",
        ),
        (
            "1 COLLATE",
            "expected a collation name, found `)`".to_string(),
            ")",
        ),
        ("'a' NOT 5", "expected `NULL`, found `5`".to_string(), "5"),
    ] {
        let sql = format!("CREATE TABLE t (a INTEGER DEFAULT {value})");
        assert_errors(&[(&sql, &message, found)]);
    }
    assert_errors(&[
        (
            "CREATE TABLE t (a INTEGER DEFAULT (1 + 1",
            "expected `)`, found end of input",
            "",
        ),
        (
            "CREATE TABLE t (a INTEGER DEFAULT ()",
            "expected an expression, found `)`",
            ")",
        ),
    ]);
}

#[test]
fn foreign_keys() {
    let actions = [
        ("SET NULL", "SetNull"),
        ("SET DEFAULT", "SetDefault"),
        ("CASCADE", "Cascade"),
        ("RESTRICT", "Restrict"),
        ("NO ACTION", "NoAction"),
        ("set null", "SetNull"),
        ("no action", "NoAction"),
        ("Cascade", "Cascade"),
    ];
    for (written, action) in actions {
        for (sql, expected) in [
            (
                format!("CREATE TABLE t (a INTEGER REFERENCES r ON DELETE {written})"),
                format!("CreateTable t (a Integer References(r OnDelete {action}))"),
            ),
            (
                format!("CREATE TABLE t (a INTEGER REFERENCES r (b) ON UPDATE {written})"),
                format!("CreateTable t (a Integer References(r(b) OnUpdate {action}))"),
            ),
            (
                format!(
                    "CREATE TABLE t (a INTEGER, FOREIGN KEY (a) REFERENCES r \
                     ON DELETE {written} ON UPDATE RESTRICT)"
                ),
                format!(
                    "CreateTable t (a Integer | ForeignKey(a) \
                     References(r OnDelete {action} OnUpdate Restrict))"
                ),
            ),
            (
                format!(
                    "CREATE TABLE t (a INTEGER, b INTEGER, FOREIGN KEY (a, b) REFERENCES r (c, d) \
                     ON UPDATE {written} ON DELETE CASCADE)"
                ),
                format!(
                    "CreateTable t (a Integer, b Integer | ForeignKey(a, b) \
                     References(r(c, d) OnDelete Cascade OnUpdate {action}))"
                ),
            ),
        ] {
            assert_eq!(render_statement(&statement(&sql)), expected, "for `{sql}`");
        }
    }
    // Both in a column, and the column's constraints going on after them.
    assert_statements(&[(
        "CREATE TABLE t (a INTEGER REFERENCES r ON UPDATE SET NULL ON DELETE NO ACTION NOT NULL)",
        "CreateTable t (a Integer References(r OnDelete NoAction OnUpdate SetNull) NotNull)",
    )]);
}

#[test]
fn foreign_key_errors() {
    let action = "expected `SET NULL`, `SET DEFAULT`, `CASCADE`, `RESTRICT` or `NO ACTION`";
    let after_column = "expected a column constraint, `,` or `)`";
    assert_errors(&[
        (
            "CREATE TABLE t (a INTEGER REFERENCES r ON DELETE CASCADE ON DELETE CASCADE)",
            "`ON DELETE` is given twice",
            "ON DELETE",
        ),
        (
            "CREATE TABLE t (a INTEGER, FOREIGN KEY (a) REFERENCES r \
             ON UPDATE CASCADE ON DELETE CASCADE ON UPDATE RESTRICT)",
            "`ON UPDATE` is given twice",
            "ON UPDATE",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES r ON INSERT CASCADE)",
            "expected `DELETE` or `UPDATE`, found `INSERT`",
            "INSERT",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES r ON CONFLICT ABORT)",
            "expected `DELETE` or `UPDATE`, found `CONFLICT`",
            "CONFLICT",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES r ON DELETE)",
            &format!("{action}, found `)`"),
            ")",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES r ON DELETE SET)",
            "expected `NULL` or `DEFAULT`, found `)`",
            ")",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES r ON DELETE NO)",
            "expected `ACTION`, found `)`",
            ")",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES r ON DELETE \"cascade\")",
            &format!("{action}, found `\"cascade\"`"),
            "\"cascade\"",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES r ON DELETE NO \"action\")",
            "expected `ACTION`, found `\"action\"`",
            "\"action\"",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES r ON DELETE IGNORE)",
            &format!("{action}, found `IGNORE`"),
            "IGNORE",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES r MATCH FULL)",
            &format!("{after_column}, found `MATCH`"),
            "MATCH",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES r DEFERRABLE INITIALLY DEFERRED)",
            &format!("{after_column}, found `DEFERRABLE`"),
            "DEFERRABLE",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES r NOT DEFERRABLE)",
            "expected `NULL`, found `DEFERRABLE`",
            "DEFERRABLE",
        ),
        // The referenced table's name has at most two parts.
        (
            "CREATE TABLE t (a INTEGER REFERENCES q.s.r)",
            &format!("{after_column}, found `.`"),
            ".",
        ),
        (
            "CREATE TABLE t (a INTEGER, FOREIGN KEY (a) REFERENCES q.s.r)",
            "expected `,` or `)`, found `.`",
            ".",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES s.)",
            "expected a table name, found `)`",
            ")",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES r ()",
            "expected a column name, found `)`",
            ")",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES r (b,)",
            "expected a column name, found `)`",
            ")",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES r (b DESC))",
            "expected `,` or `)`, found `DESC`",
            "DESC",
        ),
        (
            "CREATE TABLE t (a INTEGER, FOREIGN (a) REFERENCES r)",
            "expected `KEY`, found `(`",
            "(",
        ),
        (
            "CREATE TABLE t (a INTEGER, FOREIGN \"key\" (a) REFERENCES r)",
            "expected `KEY`, found `\"key\"`",
            "\"key\"",
        ),
        (
            "CREATE TABLE t (a INTEGER, FOREIGN KEY a REFERENCES r)",
            "expected `(`, found `a`",
            "a",
        ),
        (
            "CREATE TABLE t (a INTEGER, FOREIGN KEY ()",
            "expected a column name, found `)`",
            ")",
        ),
        (
            "CREATE TABLE t (a INTEGER, FOREIGN KEY (a) r)",
            "expected `REFERENCES`, found `r`",
            "r",
        ),
        (
            "CREATE TABLE t (a INTEGER, FOREIGN KEY (a))",
            "expected `REFERENCES`, found `)`",
            ")",
        ),
    ]);
}

/// A constraint's span runs from its `CONSTRAINT`, or its first word, to its
/// last token; the expression of a `CHECK` or a `DEFAULT (...)` is what is
/// between the parentheses.
#[test]
fn constraint_spans() {
    let sql = "CREATE TABLE t (a INTEGER NOT NULL CONSTRAINT c DEFAULT -5 CHECK (a > 0) \
               REFERENCES r (b) ON DELETE NO ACTION COLLATE x PRIMARY KEY UNIQUE \
               DEFAULT (1 + 1) DEFAULT -9223372036854775808, \
               CONSTRAINT pk PRIMARY KEY (a DESC), CHECK ((a)), FOREIGN KEY (a) REFERENCES r, \
               UNIQUE (a COLLATE c))";
    let text = |span: Span| &sql[span.start..span.end];
    let Statement::CreateTable(create) = statement(sql) else {
        panic!("expected CREATE TABLE");
    };
    let column = &create.columns[0];
    let spans: Vec<_> = column.constraints.iter().map(|c| text(c.span)).collect();
    assert_eq!(
        spans,
        [
            "NOT NULL",
            "CONSTRAINT c DEFAULT -5",
            "CHECK (a > 0)",
            "REFERENCES r (b) ON DELETE NO ACTION",
            "COLLATE x",
            "PRIMARY KEY",
            "UNIQUE",
            "DEFAULT (1 + 1)",
            "DEFAULT -9223372036854775808",
        ]
    );
    let spans: Vec<_> = create.constraints.iter().map(|c| text(c.span)).collect();
    assert_eq!(
        spans,
        [
            "CONSTRAINT pk PRIMARY KEY (a DESC)",
            "CHECK ((a))",
            "FOREIGN KEY (a) REFERENCES r",
            "UNIQUE (a COLLATE c)",
        ]
    );

    // The expressions, and the names.
    let expression = |kind: &ColumnConstraintKind| match kind {
        ColumnConstraintKind::Check(expr) | ColumnConstraintKind::Default(expr) => text(expr.span),
        _ => panic!("expected an expression, got {kind:?}"),
    };
    let constraints = &column.constraints;
    assert_eq!(expression(&constraints[1].kind), "-5");
    assert_eq!(expression(&constraints[2].kind), "a > 0");
    assert_eq!(expression(&constraints[7].kind), "1 + 1");
    assert_eq!(expression(&constraints[8].kind), "-9223372036854775808");
    assert_eq!(text(constraints[1].name.as_ref().unwrap().span), "c");
    assert_eq!(
        text(create.constraints[0].name.as_ref().unwrap().span),
        "pk"
    );
    let TableConstraintKind::Check(check) = &create.constraints[1].kind else {
        panic!("expected a CHECK");
    };
    assert_eq!(text(check.span), "(a)");
}

/// The contextual words are names in `CREATE TABLE` everywhere but their own
/// positions. `contextual_words_by_case_and_quoting` has them in their
/// positions.
#[test]
fn contextual_words_in_create_table() {
    for word in CONTEXTUAL_WORDS {
        let table = if word == "if" { "\"if\"" } else { word };
        let sql = format!(
            "CREATE TABLE {table} ({word} INTEGER PRIMARY KEY REFERENCES {word} ({word}) \
             ON DELETE CASCADE COLLATE {word}, \
             CONSTRAINT {word} UNIQUE ({word} COLLATE {word}), \
             FOREIGN KEY ({word}) REFERENCES {word} ({word}) ON UPDATE NO ACTION)"
        );
        assert_eq!(
            render_statement(&statement(&sql)),
            format!(
                "CreateTable {table} ({word} Integer PrimaryKey References({word}({word}) \
                 OnDelete Cascade) Collate({word}) | {word}:Unique({word} Collate {word}), \
                 ForeignKey({word}) References({word}({word}) OnUpdate NoAction))"
            ),
            "for `{sql}`"
        );
        let sql = format!("CREATE TABLE IF NOT EXISTS {word}.{word} ({word} TEXT)");
        assert_eq!(
            render_statement(&statement(&sql)),
            format!("CreateTable IfNotExists {word}.{word} ({word} Text)")
        );
    }
}

/// In its position a contextual word is the word in any ASCII case. Quoted it
/// is a name: an error where only the word can stand, and a name where a name
/// can stand too.
#[test]
fn contextual_words_by_case_and_quoting() {
    assert_statements(&[
        (
            "CREATE TABLE t (a INTEGER PrImArY kEy, FoReIgN KeY (a) REFERENCES r \
             ON DELETE nO AcTiOn ON UPDATE CaScAdE)",
            "CreateTable t (a Integer PrimaryKey | ForeignKey(a) \
             References(r OnDelete NoAction OnUpdate Cascade))",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES r ON DELETE ReStRiCt)",
            "CreateTable t (a Integer References(r OnDelete Restrict))",
        ),
        (
            "CREATE TABLE iF nOt ExIsTs t (a INTEGER)",
            "CreateTable IfNotExists t (a Integer)",
        ),
        ("DROP INDEX If ExIsTs i", "DropIndex IfExists i"),
        ("ALTER TABLE t ReNaMe To u", "AlterTable t RenameTable u"),
        (
            "ALTER TABLE t rEnAmE CoLuMn a TO b",
            "AlterTable t RenameColumn a b",
        ),
        (
            "ALTER TABLE t ADD cOlUmN a INTEGER",
            "AlterTable t AddColumn (a Integer)",
        ),
        ("ALTER TABLE t DROP COLUMN a", "AlterTable t DropColumn a"),
        // Quoted where a name can stand, it is a name.
        (
            "CREATE TABLE \"IF\" (a INTEGER)",
            "CreateTable \"IF\" (a Integer)",
        ),
        ("DROP INDEX \"if\"", "DropIndex \"if\""),
        (
            "ALTER TABLE t RENAME \"COLUMN\" TO b",
            "AlterTable t RenameColumn \"COLUMN\" b",
        ),
        (
            "ALTER TABLE t ADD \"column\" INTEGER",
            "AlterTable t AddColumn (\"column\" Integer)",
        ),
        (
            "ALTER TABLE t DROP \"Column\"",
            "AlterTable t DropColumn \"Column\"",
        ),
    ]);

    // Quoted where only the word can stand, it is an error.
    let action = "expected `SET NULL`, `SET DEFAULT`, `CASCADE`, `RESTRICT` or `NO ACTION`";
    assert_errors(&[
        (
            "CREATE TABLE t (a INTEGER PRIMARY \"KEY\")",
            "expected `KEY`, found `\"KEY\"`",
            "\"KEY\"",
        ),
        (
            "CREATE TABLE t (a INTEGER, FOREIGN \"Key\" (a) REFERENCES r)",
            "expected `KEY`, found `\"Key\"`",
            "\"Key\"",
        ),
        (
            "ALTER TABLE t \"RENAME\" TO u",
            "expected `RENAME`, `ADD` or `DROP`, found `\"RENAME\"`",
            "\"RENAME\"",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES r ON DELETE \"NO\" ACTION)",
            &format!("{action}, found `\"NO\"`"),
            "\"NO\"",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES r ON DELETE no \"ACTION\")",
            "expected `ACTION`, found `\"ACTION\"`",
            "\"ACTION\"",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES r ON UPDATE \"CASCADE\")",
            &format!("{action}, found `\"CASCADE\"`"),
            "\"CASCADE\"",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES r ON UPDATE \"restrict\")",
            &format!("{action}, found `\"restrict\"`"),
            "\"restrict\"",
        ),
        (
            "CREATE TABLE \"IF\" NOT EXISTS t (a INTEGER)",
            "expected `(`, found `NOT`",
            "NOT",
        ),
        (
            "DROP TABLE \"IF\" EXISTS t",
            "expected end of input, found `EXISTS`",
            "EXISTS",
        ),
    ]);
}

fn in_check(condition: &str) -> String {
    format!("CREATE TABLE t (a INTEGER CHECK ({condition}))")
}

fn in_table_check(condition: &str) -> String {
    format!("CREATE TABLE t (a INTEGER, CHECK ({condition}))")
}

fn in_default(value: &str) -> String {
    format!("CREATE TABLE t (a INTEGER DEFAULT ({value}))")
}

fn in_index(condition: &str) -> String {
    format!("CREATE INDEX i ON t (a) WHERE {condition}")
}

fn in_added_check(condition: &str) -> String {
    format!("ALTER TABLE t ADD COLUMN a INTEGER CHECK ({condition})")
}

fn in_added_default(value: &str) -> String {
    format!("ALTER TABLE t ADD a INTEGER DEFAULT ({value})")
}

/// The places a schema statement holds an expression.
const SCHEMA_WRAPPERS: [fn(&str) -> String; 6] = [
    in_check,
    in_table_check,
    in_default,
    in_index,
    in_added_check,
    in_added_default,
];

/// The limits hold in a `CHECK`, a `DEFAULT (...)` and an index's `WHERE`,
/// and in the `CHECK` and `DEFAULT (...)` of a column added by `ALTER TABLE`,
/// as they do in a query's `WHERE`: the expression takes the same levels in
/// each.
#[test]
fn limits_in_schema_statements() {
    assert_limits_in(&SCHEMA_WRAPPERS);
}

/// Checks that the three depth limits hold for an expression placed by each
/// of `wrappers`, as they do in a query's `WHERE`.
fn assert_limits_in(wrappers: &[fn(&str) -> String]) {
    for wrap in wrappers {
        assert_limit(63, TOO_DEEP, |depth| wrap(&parenthesised(depth, "1")));
        assert_limit(63, TOO_DEEP, |depth| {
            wrap(&format!("{}1", "NOT ".repeat(depth)))
        });
        assert_limit(31, TOO_DEEP, |depth| wrap(&wrapped("f(", ")", depth, "1")));
        assert_limit(MAX_HEIGHT - 1, TOO_DEEP, |operators| {
            wrap(&chain(operators))
        });
        assert_limit(16, SUBQUERIES_TOO_DEEP, |levels| {
            wrap(&nested_exists(levels, "1"))
        });
        assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
            wrap(&format!(
                "EXISTS (SELECT * FROM s WHERE {})",
                chain(operators)
            ))
        });
        assert_limit(16, SUBQUERIES_TOO_DEEP, |levels| {
            wrap(&nested_quantified(levels, "1"))
        });
        assert_limit(MAX_HEIGHT - 1, TOO_DEEP, |count| {
            wrap(&quantified_chain(count))
        });
        // Rows nested through their first and their last elements, and a row of the
        // tallest element.
        assert_limit(62, TOO_DEEP, |depth| {
            wrap(&wrapped("(", ", 2)", depth, "1"))
        });
        assert_limit(31, TOO_DEEP, |depth| {
            wrap(&wrapped("(1, ", ")", depth, "1"))
        });
        assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
            wrap(&format!("(1, {})", chain(operators)))
        });
        // A scalar subquery and fifteen in FROM below it leave room for 30
        // nested casts, a case of the stack test.
        assert_limit(30, TOO_DEEP, |depth| {
            let innermost = wrapped("CAST(", " AS TEXT)", depth, "1.5");
            let nest = nested_in_from(15, &format!("SELECT {innermost} FROM t"));
            wrap(&format!("({nest})"))
        });
    }
}

#[test]
fn create_index() {
    assert_statements(&[
        ("CREATE INDEX i ON t (a)", "CreateIndex i On t (a)"),
        (
            "CREATE UNIQUE INDEX IF NOT EXISTS s.i ON t (a COLLATE nocase DESC, b ASC, c) \
             WHERE a > 0 AND b IS NOT NULL;",
            "CreateIndex Unique IfNotExists s.i On t (a Collate nocase Desc, b, c) \
             Where (And (Gt a 0) (IsNotNull b))",
        ),
        (
            "create unique index i on t (a)",
            "CreateIndex Unique i On t (a)",
        ),
        (
            "CREATE INDEX \"my schema\".\"my index\" ON \"my table\" (\"my col\" COLLATE \"c\")",
            "CreateIndex \"my schema\".\"my index\" On \"my table\" (\"my col\" Collate \"c\")",
        ),
        (
            "CREATE INDEX \"if\" ON t (a)",
            "CreateIndex \"if\" On t (a)",
        ),
        (
            "CREATE INDEX IF NOT EXISTS if ON t (a)",
            "CreateIndex IfNotExists if On t (a)",
        ),
        // What a partial index's condition may hold is not the parser's to
        // say.
        (
            "CREATE INDEX i ON t (a) WHERE a IN (SELECT b FROM s) OR ?",
            "CreateIndex i On t (a) Where (Or (In a [s]) ?)",
        ),
    ]);
    for word in CONTEXTUAL_WORDS {
        let index = if word == "if" { "\"if\"" } else { word };
        let sql = format!(
            "CREATE INDEX {index} ON {word} ({word} COLLATE {word} DESC, {word}) WHERE {word}"
        );
        assert_eq!(
            render_statement(&statement(&sql)),
            format!(
                "CreateIndex {index} On {word} ({word} Collate {word} Desc, {word}) Where {word}"
            ),
            "for `{sql}`"
        );
    }
}

#[test]
fn create_index_errors() {
    assert_errors(&[
        (
            "CREATE UNIQUE TABLE t (a INTEGER)",
            "expected `INDEX`, found `TABLE`",
            "TABLE",
        ),
        ("CREATE UNIQUE", "expected `INDEX`, found end of input", ""),
        (
            "CREATE INDEX",
            "expected an index name, found end of input",
            "",
        ),
        (
            "CREATE INDEX ON t (a)",
            "expected an index name, found `ON`",
            "ON",
        ),
        // `IF` is always the word after `CREATE [UNIQUE] INDEX`.
        (
            "CREATE INDEX if ON t (a)",
            "expected `NOT`, found `ON`",
            "ON",
        ),
        (
            "CREATE UNIQUE INDEX if ON t (a)",
            "expected `NOT`, found `ON`",
            "ON",
        ),
        ("CREATE INDEX i t (a)", "expected `ON`, found `t`", "t"),
        (
            "CREATE INDEX s.i.j ON t (a)",
            "expected `ON`, found `.`",
            ".",
        ),
        (
            "CREATE INDEX i ON t",
            "expected `(`, found end of input",
            "",
        ),
        // The indexed table's name has at most two parts.
        (
            "CREATE INDEX i ON q.s.t (a)",
            "expected `(`, found `.`",
            ".",
        ),
        (
            "CREATE INDEX i ON s. (a)",
            "expected a table name, found `(`",
            "(",
        ),
        (
            "CREATE INDEX i ON t ()",
            "expected a column name, found `)`",
            ")",
        ),
        (
            "CREATE INDEX i ON t (a,)",
            "expected a column name, found `)`",
            ")",
        ),
        // An indexed column is a name, not an expression.
        (
            "CREATE INDEX i ON t (a + 1)",
            "expected `,` or `)`, found `+`",
            "+",
        ),
        (
            "CREATE INDEX i ON t (lower(a))",
            "expected `,` or `)`, found `(`",
            "(",
        ),
        (
            "CREATE INDEX i ON t ('a')",
            "expected a column name, found `'a'`",
            "'a'",
        ),
        (
            "CREATE INDEX i ON t ((a))",
            "expected a column name, found `(`",
            "(",
        ),
        (
            "CREATE INDEX i ON t (a NULLS FIRST)",
            "expected `,` or `)`, found `NULLS`",
            "NULLS",
        ),
        (
            "CREATE INDEX i ON t (a DESC NULLS LAST)",
            "expected `,` or `)`, found `NULLS`",
            "NULLS",
        ),
        (
            "CREATE INDEX i ON t (a COLLATE 'nocase')",
            "expected a collation name, found `'nocase'`",
            "'nocase'",
        ),
        (
            "CREATE INDEX i ON t (a) WHERE",
            "expected an expression, found end of input",
            "",
        ),
        (
            "CREATE INDEX i ON t (a) WHERE a b",
            "expected end of input, found `b`",
            "b",
        ),
        (
            "CREATE INDEX i ON t (a) USING btree",
            "expected end of input, found `USING`",
            "USING",
        ),
        (
            "CREATE INDEX i ON t (a) WHERE a; DROP INDEX i",
            "expected end of input, found `DROP`",
            "DROP",
        ),
    ]);
}

#[test]
fn alter_table() {
    assert_statements(&[
        ("ALTER TABLE t RENAME TO u", "AlterTable t RenameTable u"),
        (
            "alter table s.t rename to \"u v\";",
            "AlterTable s.t RenameTable \"u v\"",
        ),
        (
            "ALTER TABLE t RENAME a TO b",
            "AlterTable t RenameColumn a b",
        ),
        (
            "ALTER TABLE t RENAME COLUMN a TO b",
            "AlterTable t RenameColumn a b",
        ),
        (
            "ALTER TABLE t ADD a INTEGER",
            "AlterTable t AddColumn (a Integer)",
        ),
        (
            "ALTER TABLE t ADD COLUMN a TEXT NOT NULL DEFAULT 'x' COLLATE nocase \
             REFERENCES r (b) ON DELETE SET NULL",
            "AlterTable t AddColumn (a Text NotNull Default('x') Collate(nocase) \
             References(r(b) OnDelete SetNull))",
        ),
        ("ALTER TABLE t DROP a", "AlterTable t DropColumn a"),
        ("ALTER TABLE t DROP COLUMN a", "AlterTable t DropColumn a"),
        (
            "ALTER TABLE \"if\".\"t\" DROP COLUMN \"column\"",
            "AlterTable \"if\".\"t\" DropColumn \"column\"",
        ),
        // Quoted, `column` is a name.
        (
            "ALTER TABLE t RENAME \"column\" TO a",
            "AlterTable t RenameColumn \"column\" a",
        ),
        (
            "ALTER TABLE t ADD \"column\" INTEGER",
            "AlterTable t AddColumn (\"column\" Integer)",
        ),
        (
            "ALTER TABLE t DROP \"column\"",
            "AlterTable t DropColumn \"column\"",
        ),
    ]);
    for word in CONTEXTUAL_WORDS {
        for (sql, expected) in [
            (
                format!("ALTER TABLE {word}.{word} RENAME TO {word}"),
                format!("AlterTable {word}.{word} RenameTable {word}"),
            ),
            (
                format!("ALTER TABLE {word} RENAME COLUMN {word} TO {word}"),
                format!("AlterTable {word} RenameColumn {word} {word}"),
            ),
            (
                format!("ALTER TABLE {word} ADD COLUMN {word} BLOB COLLATE {word}"),
                format!("AlterTable {word} AddColumn ({word} Blob Collate({word}))"),
            ),
            (
                format!("ALTER TABLE {word} DROP COLUMN {word}"),
                format!("AlterTable {word} DropColumn {word}"),
            ),
        ] {
            assert_eq!(render_statement(&statement(&sql)), expected, "for `{sql}`");
        }
        if word != "column" {
            for (sql, expected) in [
                (
                    format!("ALTER TABLE t RENAME {word} TO {word}"),
                    format!("AlterTable t RenameColumn {word} {word}"),
                ),
                (
                    format!("ALTER TABLE t ADD {word} REAL"),
                    format!("AlterTable t AddColumn ({word} Real)"),
                ),
                (
                    format!("ALTER TABLE t DROP {word}"),
                    format!("AlterTable t DropColumn {word}"),
                ),
            ] {
                assert_eq!(render_statement(&statement(&sql)), expected, "for `{sql}`");
            }
        }
    }

    // A constraint that ends the input ends with its last token.
    let sql = "ALTER TABLE t ADD a INTEGER NOT NULL";
    let Statement::AlterTable(alter) = statement(sql) else {
        panic!("expected ALTER TABLE");
    };
    let AlterAction::AddColumn(column) = alter.action else {
        panic!("expected ADD");
    };
    let span = column.constraints[0].span;
    assert_eq!(&sql[span.start..span.end], "NOT NULL");
}

#[test]
fn alter_table_errors() {
    let types = "expected `INTEGER`, `REAL`, `TEXT`, `BLOB` or `BOOLEAN`";
    let action = "expected `RENAME`, `ADD` or `DROP`";
    assert_errors(&[
        ("ALTER", "expected `TABLE`, found end of input", ""),
        (
            "ALTER INDEX i RENAME TO j",
            "expected `TABLE`, found `INDEX`",
            "INDEX",
        ),
        (
            "ALTER TABLE",
            "expected a table name, found end of input",
            "",
        ),
        (
            "ALTER TABLE t",
            &format!("{action}, found end of input"),
            "",
        ),
        (
            "ALTER TABLE s.t.u RENAME TO v",
            &format!("{action}, found `.`"),
            ".",
        ),
        // Quoted, `rename` is a name.
        (
            "ALTER TABLE t \"rename\" TO u",
            &format!("{action}, found `\"rename\"`"),
            "\"rename\"",
        ),
        // One action, of the four.
        (
            "ALTER TABLE t ALTER COLUMN a TEXT",
            &format!("{action}, found `ALTER`"),
            "ALTER",
        ),
        (
            "ALTER TABLE t RENAME TO u, ADD a INTEGER",
            "expected end of input, found `,`",
            ",",
        ),
        (
            "ALTER TABLE t ADD a INTEGER, b INTEGER",
            "expected a column constraint or end of input, found `,`",
            ",",
        ),
        (
            "ALTER TABLE t DROP a, b",
            "expected end of input, found `,`",
            ",",
        ),
        (
            "ALTER TABLE t ADD CONSTRAINT c UNIQUE (a)",
            "expected a column name, found `CONSTRAINT`",
            "CONSTRAINT",
        ),
        (
            "ALTER TABLE t ADD PRIMARY KEY (a)",
            "expected a column name, found `PRIMARY`",
            "PRIMARY",
        ),
        (
            "ALTER TABLE t DROP CONSTRAINT c",
            "expected a column name, found `CONSTRAINT`",
            "CONSTRAINT",
        ),
        // RENAME.
        (
            "ALTER TABLE t RENAME",
            "expected `TO`, `COLUMN` or a column name, found end of input",
            "",
        ),
        (
            "ALTER TABLE t RENAME 5 TO b",
            "expected `TO`, `COLUMN` or a column name, found `5`",
            "5",
        ),
        (
            "ALTER TABLE t RENAME COLUMN 5 TO b",
            "expected a column name, found `5`",
            "5",
        ),
        (
            "ALTER TABLE t RENAME TO",
            "expected a table name, found end of input",
            "",
        ),
        // The new name takes no qualifier.
        (
            "ALTER TABLE t RENAME TO s.u",
            "expected end of input, found `.`",
            ".",
        ),
        (
            "ALTER TABLE t RENAME a",
            "expected `TO`, found end of input",
            "",
        ),
        ("ALTER TABLE t RENAME a b", "expected `TO`, found `b`", "b"),
        (
            "ALTER TABLE t RENAME a TO",
            "expected a column name, found end of input",
            "",
        ),
        (
            "ALTER TABLE t RENAME COLUMN TO b",
            "expected a column name, found `TO`",
            "TO",
        ),
        // A bare `column` after `RENAME`, `ADD` or `DROP` is always the word.
        (
            "ALTER TABLE t RENAME column TO b",
            "expected a column name, found `TO`",
            "TO",
        ),
        (
            "ALTER TABLE t ADD column INTEGER",
            &format!("{types}, found end of input"),
            "",
        ),
        (
            "ALTER TABLE t DROP column",
            "expected a column name, found end of input",
            "",
        ),
        // ADD.
        (
            "ALTER TABLE t ADD",
            "expected a column name, found end of input",
            "",
        ),
        (
            "ALTER TABLE t ADD a",
            &format!("{types}, found end of input"),
            "",
        ),
        (
            "ALTER TABLE t ADD a INTEGER NOT",
            "expected `NULL`, found end of input",
            "",
        ),
        (
            "ALTER TABLE t ADD a INTEGER PRIMARY KEY (a)",
            "expected a column constraint or end of input, found `(`",
            "(",
        ),
        (
            "ALTER TABLE t ADD a INTEGER NULL",
            "expected a column constraint or end of input, found `NULL`",
            "NULL",
        ),
        (
            "ALTER TABLE t ADD a INTEGER NOT NULL; DROP TABLE t",
            "expected end of input, found `DROP`",
            "DROP",
        ),
        (
            "ALTER TABLE t DROP",
            "expected a column name, found end of input",
            "",
        ),
    ]);
}

// Data statements, views and transaction ends.

/// The words the data statements and the ends of a transaction reserve.
const DATA_WORDS: [&str; 5] = ["insert", "into", "values", "commit", "rollback"];

#[test]
fn data_words_are_reserved() {
    assert_reserved(&DATA_WORDS);
}

#[test]
fn views() {
    assert_statements(&[
        ("CREATE VIEW v AS SELECT * FROM t", "CreateView v As [t]"),
        (
            "create view if not exists s.v (a, \"b c\") as select a, b from t where a = 1;",
            "CreateView IfNotExists s.v (a, \"b c\") As [t (Eq a 1)]",
        ),
        (
            "CrEaTe ViEw v (a) AS SELECT a FROM t",
            "CreateView v (a) As [t]",
        ),
        (
            "CREATE VIEW \"my schema\".\"my view\" AS SELECT * FROM t",
            "CreateView \"my schema\".\"my view\" As [t]",
        ),
        // The query is a whole query: a `UNION`, with its `ORDER BY` and
        // `LIMIT`.
        (
            "CREATE VIEW v AS SELECT a FROM t UNION ALL SELECT b FROM s WHERE b > 0 \
             ORDER BY 1 DESC, a LIMIT 10 OFFSET 2",
            "CreateView v As [t] UnionAll [s (Gt b 0)] OrderBy 1 Desc, a Limit 10 Offset 2",
        ),
        (
            "CREATE VIEW v AS SELECT a FROM t UNION SELECT b FROM s",
            "CreateView v As [t] Union [s]",
        ),
        (
            "CREATE VIEW v AS SELECT * FROM (SELECT * FROM t WHERE a IN (SELECT b FROM s)) x",
            "CreateView v As [[t (In a [s])] AS x]",
        ),
        // What the query may hold is not checked, nor the length of the
        // column list against it, nor a column named twice.
        (
            "CREATE VIEW v AS SELECT * FROM t WHERE a = :x",
            "CreateView v As [t (Eq a :x)]",
        ),
        (
            "CREATE VIEW v (a, a, b) AS SELECT x FROM t",
            "CreateView v (a, a, b) As [t]",
        ),
        // `IF` is the word bare and a name quoted, and a name is looked for
        // after `IF NOT EXISTS` and `IF EXISTS`.
        (
            "CREATE VIEW \"if\" AS SELECT * FROM t",
            "CreateView \"if\" As [t]",
        ),
        (
            "CREATE VIEW IF NOT EXISTS if AS SELECT * FROM t",
            "CreateView IfNotExists if As [t]",
        ),
        // `VIEW` is a name everywhere but after `CREATE` and `DROP`.
        (
            "CREATE VIEW view (view) AS SELECT view FROM view",
            "CreateView view (view) As [view]",
        ),
        ("DROP VIEW v", "DropView v"),
        ("drop view if exists s.v;", "DropView IfExists s.v"),
        ("DrOp ViEw If ExIsTs v", "DropView IfExists v"),
        (
            "DROP VIEW \"my schema\".\"my view\"",
            "DropView \"my schema\".\"my view\"",
        ),
        ("DROP VIEW \"if\"", "DropView \"if\""),
        ("DROP VIEW IF EXISTS if", "DropView IfExists if"),
        ("DROP VIEW view", "DropView view"),
        ("DROP TABLE view", "DropTable view"),
        ("DROP INDEX IF EXISTS view", "DropIndex IfExists view"),
    ]);

    // The parts of the tree a shape does not show.
    let sql = "CREATE VIEW s . \"v\" (a, b) AS SELECT x FROM t ORDER BY x LIMIT 1";
    let Statement::CreateView(create) = statement(sql) else {
        panic!("expected CREATE VIEW");
    };
    assert!(!create.if_not_exists);
    let schema = create.name.schema.expect("the name has a schema");
    assert_eq!(&sql[schema.span.start..schema.span.end], "s");
    let name = &create.name.name;
    assert_eq!(&sql[name.span.start..name.span.end], "\"v\"");
    assert!(name.quoted && !schema.quoted);
    let [a, b] = create.columns.as_slice() else {
        panic!("expected two columns");
    };
    assert_eq!((&*a.name, &*b.name), ("a", "b"));
    assert_eq!(&sql[b.span.start..b.span.end], "b");
    assert!(create.query.compounds.is_empty());
    assert_eq!(render_projection(&create.query.select), ["x"]);
    assert_eq!(describe_order_by(&create.query).len(), 1);
    assert_eq!(describe_limit(&create.query), Some(("1".to_string(), None)));
}

#[test]
fn view_errors() {
    let create = "expected `TABLE`, `UNIQUE`, `INDEX` or `VIEW`";
    assert_errors(&[
        (
            "CREATE VIEW",
            "expected a view name, found end of input",
            "",
        ),
        ("CREATE VIEW v", "expected `AS`, found end of input", ""),
        (
            "CREATE VIEW v AS",
            "expected `SELECT`, found end of input",
            "",
        ),
        (
            "CREATE VIEW v SELECT * FROM t",
            "expected `AS`, found `SELECT`",
            "SELECT",
        ),
        (
            "CREATE VIEW 'v' AS SELECT * FROM t",
            "expected a view name, found `'v'`",
            "'v'",
        ),
        (
            "CREATE VIEW s.v.w AS SELECT * FROM t",
            "expected `AS`, found `.`",
            ".",
        ),
        // The query starts with `SELECT`: no parentheses around it.
        (
            "CREATE VIEW v AS (SELECT * FROM t)",
            "expected `SELECT`, found `(`",
            "(",
        ),
        (
            "CREATE VIEW v AS CREATE VIEW w AS SELECT * FROM t",
            "expected `SELECT`, found `CREATE`",
            "CREATE",
        ),
        // The column list holds names alone, at least one.
        (
            "CREATE VIEW v () AS SELECT * FROM t",
            "expected a column name, found `)`",
            ")",
        ),
        (
            "CREATE VIEW v (a,) AS SELECT * FROM t",
            "expected a column name, found `)`",
            ")",
        ),
        (
            "CREATE VIEW v (a b) AS SELECT * FROM t",
            "expected `,` or `)`, found `b`",
            "b",
        ),
        (
            "CREATE VIEW v (a COLLATE nocase) AS SELECT * FROM t",
            "expected `,` or `)`, found `COLLATE`",
            "COLLATE",
        ),
        (
            "CREATE VIEW v (a DESC) AS SELECT * FROM t",
            "expected `,` or `)`, found `DESC`",
            "DESC",
        ),
        (
            "CREATE VIEW v ('a') AS SELECT * FROM t",
            "expected a column name, found `'a'`",
            "'a'",
        ),
        (
            "CREATE VIEW v (t.a) AS SELECT * FROM t",
            "expected `,` or `)`, found `.`",
            ".",
        ),
        // What is left out.
        (
            "CREATE OR REPLACE VIEW v AS SELECT * FROM t",
            &format!("{create}, found `OR`"),
            "OR",
        ),
        (
            "CREATE TEMP VIEW v AS SELECT * FROM t",
            &format!("{create}, found `TEMP`"),
            "TEMP",
        ),
        (
            "CREATE UNIQUE VIEW v AS SELECT * FROM t",
            "expected `INDEX`, found `VIEW`",
            "VIEW",
        ),
        // `WITH` is no word here, so it is the table's alias.
        (
            "CREATE VIEW v AS SELECT * FROM t WITH CHECK OPTION",
            "expected end of input, found `CHECK`",
            "CHECK",
        ),
        (
            "CREATE VIEW v AS SELECT * FROM t; DROP VIEW v",
            "expected end of input, found `DROP`",
            "DROP",
        ),
        // `VIEW` is a contextual word: quoted, it is a name, and no name can
        // stand there.
        (
            "CREATE \"view\" v AS SELECT * FROM t",
            &format!("{create}, found `\"view\"`"),
            "\"view\"",
        ),
        (
            "DROP \"VIEW\" v",
            "expected `TABLE`, `INDEX` or `VIEW`, found `\"VIEW\"`",
            "\"VIEW\"",
        ),
        // `IF` is always the word where it can stand.
        (
            "CREATE VIEW if AS SELECT * FROM t",
            "expected `NOT`, found `AS`",
            "AS",
        ),
        (
            "CREATE VIEW IF EXISTS v AS SELECT * FROM t",
            "expected `NOT`, found `EXISTS`",
            "EXISTS",
        ),
        ("DROP VIEW if", "expected `EXISTS`, found end of input", ""),
        (
            "DROP VIEW IF NOT EXISTS v",
            "expected `EXISTS`, found `NOT`",
            "NOT",
        ),
        (
            "DROP VIEW \"if\" EXISTS v",
            "expected end of input, found `EXISTS`",
            "EXISTS",
        ),
        ("DROP VIEW", "expected a view name, found end of input", ""),
        (
            "DROP VIEW IF EXISTS",
            "expected a view name, found end of input",
            "",
        ),
        ("DROP VIEW a.b.c", "expected end of input, found `.`", "."),
        ("DROP VIEW v, w", "expected end of input, found `,`", ","),
        (
            "DROP VIEW v CASCADE",
            "expected end of input, found `CASCADE`",
            "CASCADE",
        ),
    ]);
}

#[test]
fn transaction_ends() {
    assert_statements(&[
        ("COMMIT", "Commit"),
        ("commit;", "Commit"),
        ("CoMmIt ;", "Commit"),
        ("ROLLBACK", "Rollback"),
        ("rollback;", "Rollback"),
        ("  /* done */ RoLlBaCk -- all of it", "Rollback"),
    ]);
    assert_eq!(statement("COMMIT"), Statement::Commit);
    assert_eq!(statement("ROLLBACK"), Statement::Rollback);

    // The bare word, and no statement that opens a transaction.
    assert_errors(&[
        ("COMMIT WORK", "expected end of input, found `WORK`", "WORK"),
        (
            "COMMIT TRANSACTION",
            "expected end of input, found `TRANSACTION`",
            "TRANSACTION",
        ),
        (
            "ROLLBACK TRANSACTION",
            "expected end of input, found `TRANSACTION`",
            "TRANSACTION",
        ),
        ("ROLLBACK TO s", "expected end of input, found `TO`", "TO"),
        (
            "COMMIT ROLLBACK",
            "expected end of input, found `ROLLBACK`",
            "ROLLBACK",
        ),
        (
            "COMMIT; COMMIT",
            "expected end of input, found `COMMIT`",
            "COMMIT",
        ),
        ("COMMIT;;", "expected end of input, found `;`", ";"),
        ("END", "expected a statement, found `END`", "END"),
        ("BEGIN", "expected a statement, found `BEGIN`", "BEGIN"),
        (
            "BEGIN TRANSACTION",
            "expected a statement, found `BEGIN`",
            "BEGIN",
        ),
        (
            "START TRANSACTION",
            "expected a statement, found `START`",
            "START",
        ),
        (
            "SAVEPOINT s",
            "expected a statement, found `SAVEPOINT`",
            "SAVEPOINT",
        ),
        (
            "\"commit\"",
            "expected a statement, found `\"commit\"`",
            "\"commit\"",
        ),
    ]);
}

/// `EXPLAIN` before each kind of statement, in any case, with and without a `;`
/// (`docs/sql-explain-plan.md`, section 3): the statement it holds is the one parsed
/// without it, and its spans are of the whole text.
#[test]
fn explain_before_each_statement() {
    let statements = [
        "SELECT a FROM t",
        "SELECT a FROM t UNION SELECT b FROM u ORDER BY 1 LIMIT 2",
        "INSERT INTO t VALUES (1)",
        "INSERT INTO t (a) SELECT b FROM u",
        "UPDATE t SET a = 1 WHERE b = 2",
        "DELETE FROM t WHERE a = 1 ORDER BY a LIMIT 1",
        "CREATE TABLE t (a INTEGER PRIMARY KEY)",
        "CREATE TABLE IF NOT EXISTS t (a INTEGER)",
        "DROP TABLE t",
        "ALTER TABLE t ADD b TEXT",
        "CREATE UNIQUE INDEX i ON t (a)",
        "DROP INDEX IF EXISTS i",
        "CREATE VIEW v AS SELECT a FROM t",
        "DROP VIEW v",
        "COMMIT",
        "ROLLBACK",
    ];
    for text in statements {
        let inner = render_statement(&statement(text));
        for (prefix, form) in [
            ("EXPLAIN ", "Explain"),
            ("explain ", "Explain"),
            ("ExPlAiN\n", "Explain"),
            ("  /* a plan */ EXPLAIN -- of\n", "Explain"),
            ("EXPLAIN ESTIMATE ", "ExplainEstimate"),
            ("explain estimate ", "ExplainEstimate"),
            ("EXPLAIN\n/* with numbers */ EsTiMaTe\n", "ExplainEstimate"),
        ] {
            for end in ["", ";", " ;"] {
                let sql = format!("{prefix}{text}{end}");
                assert_eq!(
                    render_statement(&statement(&sql)),
                    format!("{form} {inner}"),
                    "for `{sql}`"
                );
            }
        }
    }
    // The statement inside is the one parsed alone, its spans of the whole text.
    for (sql, flag) in [
        ("EXPLAIN SELECT a FROM t WHERE b = 1", false),
        ("EXPLAIN ESTIMATE SELECT a FROM t WHERE b = 1", true),
    ] {
        let Statement::Explain {
            estimate,
            statement: explained,
        } = statement(sql)
        else {
            panic!("not an EXPLAIN");
        };
        assert_eq!(estimate, flag);
        let Statement::Query(query) = *explained else {
            panic!("not a query");
        };
        let selection = query.select.selection.expect("a WHERE");
        assert_eq!(&sql[selection.span.start..selection.span.end], "b = 1");
    }
    // `EXPLAIN` holds the statement boxed, so a statement is as large as it was.
    assert_eq!(std::mem::size_of::<Statement>(), 384);
}

/// What `EXPLAIN` refuses: a second `EXPLAIN`, SQLite's `EXPLAIN QUERY PLAN`, the word
/// quoted, and no statement after it.
#[test]
fn explain_errors() {
    assert_errors(&[
        (
            "EXPLAIN EXPLAIN SELECT a FROM t",
            "expected a statement, found `EXPLAIN`",
            "EXPLAIN",
        ),
        (
            "explain Explain SELECT a FROM t",
            "expected a statement, found `Explain`",
            "Explain",
        ),
        (
            "EXPLAIN QUERY PLAN SELECT a FROM t",
            "expected a statement, found `QUERY`",
            "QUERY",
        ),
        (
            "\"explain\" SELECT a FROM t",
            "expected a statement, found `\"explain\"`",
            "\"explain\"",
        ),
        ("EXPLAIN", "expected a statement, found end of input", ""),
        ("EXPLAIN ;", "expected a statement, found `;`", ";"),
        (
            "EXPLAIN SELECT a FROM t; SELECT b FROM t",
            "expected end of input, found `SELECT`",
            "SELECT",
        ),
        (
            "SELECT a FROM t u EXPLAIN",
            "expected end of input, found `EXPLAIN`",
            "EXPLAIN",
        ),
    ]);
}

/// What `EXPLAIN ESTIMATE` refuses: an `EXPLAIN` after it, the word twice, the word
/// quoted, the word before `EXPLAIN` or alone, and no statement after it.
#[test]
fn explain_estimate_errors() {
    assert_errors(&[
        (
            "EXPLAIN ESTIMATE EXPLAIN SELECT a FROM t",
            "expected a statement, found `EXPLAIN`",
            "EXPLAIN",
        ),
        (
            "EXPLAIN ESTIMATE ESTIMATE SELECT a FROM t",
            "expected a statement, found `ESTIMATE`",
            "ESTIMATE",
        ),
        (
            "EXPLAIN \"estimate\" SELECT a FROM t",
            "expected a statement, found `\"estimate\"`",
            "\"estimate\"",
        ),
        (
            "ESTIMATE SELECT a FROM t",
            "expected a statement, found `ESTIMATE`",
            "ESTIMATE",
        ),
        (
            "ESTIMATE EXPLAIN SELECT a FROM t",
            "expected a statement, found `ESTIMATE`",
            "ESTIMATE",
        ),
        (
            "EXPLAIN ESTIMATE",
            "expected a statement, found end of input",
            "",
        ),
        ("EXPLAIN ESTIMATE ;", "expected a statement, found `;`", ";"),
    ]);
}

/// `ANALYZE` bare and with a name, quoted and qualified, in any case and with a `;`
/// (`docs/sql-statistics-plan.md`, section 6).
#[test]
fn analyze_with_a_name_or_none() {
    for (sql, tree) in [
        ("ANALYZE", "Analyze"),
        ("analyze;", "Analyze"),
        ("  AnAlYzE -- every table\n ;", "Analyze"),
        ("ANALYZE users", "Analyze users"),
        ("analyze users ;", "Analyze users"),
        ("ANALYZE \"My Table\"", "Analyze \"My Table\""),
        ("ANALYZE main.users", "Analyze main.users"),
        ("ANALYZE \"main\".\"users\";", "Analyze \"main\".\"users\""),
        ("ANALYZE analyze", "Analyze analyze"),
        ("ANALYZE explain", "Analyze explain"),
    ] {
        assert_eq!(render_statement(&statement(sql)), tree, "for `{sql}`");
    }
    let Statement::Analyze(Some(name)) = statement("ANALYZE s.t") else {
        panic!("not an ANALYZE of a table");
    };
    assert_eq!(&*name.schema.expect("a schema").name, "s");
    assert_eq!(&*name.name.name, "t");
    assert_eq!(statement("ANALYZE"), Statement::Analyze(None));
}

/// `analyze` is a name everywhere but as a statement's first token: a column, a table, an
/// alias, a function and an index.
#[test]
fn analyze_is_a_name_elsewhere() {
    let sql = "SELECT analyze, a.analyze AS analyze, analyze(1) FROM analyze AS a";
    let select = select(sql);
    let rendered: Vec<String> = select
        .projection
        .iter()
        .map(|item| match item {
            SelectItem::Expr { expr, alias } => match alias {
                Some(alias) => format!("{} AS {}", render(expr), show(alias)),
                None => render(expr),
            },
            other => panic!("not an expression: {other:?}"),
        })
        .collect();
    assert_eq!(rendered, ["analyze", "a.analyze AS analyze", "analyze(1)"]);
    assert_statements(&[
        ("SELECT analyze FROM analyze", "Query [analyze]"),
        ("DROP TABLE analyze", "DropTable analyze"),
        (
            "EXPLAIN DELETE FROM analyze WHERE analyze = 1",
            "Explain Delete analyze Where (Eq analyze 1)",
        ),
    ]);
    statement("CREATE TABLE analyze (analyze INTEGER)");
    statement("CREATE INDEX analyze ON analyze (analyze)");
}

/// What `ANALYZE` refuses: anything after the name, a name that is not one, the word
/// quoted, and the word after `EXPLAIN` or `EXPLAIN ESTIMATE`, whatever follows.
#[test]
fn analyze_errors() {
    assert_errors(&[
        ("ANALYZE users u", "expected end of input, found `u`", "u"),
        (
            "ANALYZE users WHERE a = 1",
            "expected end of input, found `WHERE`",
            "WHERE",
        ),
        ("ANALYZE a.b.c", "expected end of input, found `.`", "."),
        ("ANALYZE 1", "expected a table name, found `1`", "1"),
        ("ANALYZE (users)", "expected a table name, found `(`", "("),
        (
            "\"analyze\" users",
            "expected a statement, found `\"analyze\"`",
            "\"analyze\"",
        ),
        (
            "ANALYZE ANALYZE users",
            "expected end of input, found `users`",
            "users",
        ),
        (
            "EXPLAIN ANALYZE users",
            "`EXPLAIN ANALYZE` is not supported",
            "ANALYZE",
        ),
        (
            "EXPLAIN ANALYZE",
            "`EXPLAIN ANALYZE` is not supported",
            "ANALYZE",
        ),
        (
            "explain analyze SELECT a FROM t",
            "`EXPLAIN ANALYZE` is not supported",
            "analyze",
        ),
        (
            "EXPLAIN ESTIMATE ANALYZE users",
            "`EXPLAIN ANALYZE` is not supported",
            "ANALYZE",
        ),
        (
            "EXPLAIN ESTIMATE analyze; garbage",
            "`EXPLAIN ANALYZE` is not supported",
            "analyze",
        ),
    ]);
}

/// `estimate` is a name everywhere but right after `EXPLAIN`: a column, a table, an alias
/// and a function, and the first name of a statement under `EXPLAIN ESTIMATE`.
#[test]
fn estimate_is_a_name_elsewhere() {
    let sql = "SELECT estimate, e.estimate AS estimate, estimate(1) FROM estimate AS e";
    let select = select(sql);
    let rendered: Vec<String> = select
        .projection
        .iter()
        .map(|item| match item {
            SelectItem::Expr { expr, alias } => match alias {
                Some(alias) => format!("{} AS {}", render(expr), show(alias)),
                None => render(expr),
            },
            other => panic!("not an expression: {other:?}"),
        })
        .collect();
    assert_eq!(
        rendered,
        ["estimate", "e.estimate AS estimate", "estimate(1)"]
    );
    assert_statements(&[
        ("EXPLAIN SELECT estimate FROM t", "Explain Query [t]"),
        (
            "EXPLAIN ESTIMATE SELECT estimate FROM estimate",
            "ExplainEstimate Query [estimate]",
        ),
        (
            "EXPLAIN ESTIMATE DELETE FROM estimate WHERE estimate = 1",
            "ExplainEstimate Delete estimate Where (Eq estimate 1)",
        ),
    ]);
}

/// `explain` is a name everywhere but a statement's first word: a column, a table, an
/// alias and a function, as in SQLite.
#[test]
fn explain_is_a_name_elsewhere() {
    let sql = "SELECT explain, e.explain AS explain, explain(1) FROM explain AS e";
    let select = select(sql);
    let rendered: Vec<String> = select
        .projection
        .iter()
        .map(|item| match item {
            SelectItem::Expr { expr, alias } => match alias {
                Some(alias) => format!("{} AS {}", render(expr), show(alias)),
                None => render(expr),
            },
            other => panic!("not an expression: {other:?}"),
        })
        .collect();
    assert_eq!(rendered, ["explain", "e.explain AS explain", "explain(1)"]);
    let tables: Vec<_> = select.from.iter().map(render_from_item).collect();
    assert_eq!(tables, ["explain AS e"]);
    assert_statements(&[
        (
            "EXPLAIN SELECT explain FROM explain",
            "Explain Query [explain]",
        ),
        (
            "INSERT INTO explain (explain) VALUES (explain)",
            "Insert explain (explain) Values (explain)",
        ),
        (
            "EXPLAIN DELETE FROM explain WHERE explain = 1",
            "Explain Delete explain Where (Eq explain 1)",
        ),
    ]);
}

/// A schema qualifier stands on a table in `FROM` and `JOIN`, with an alias
/// after it as after a name. In an expression the table is still `t`.
#[test]
fn qualified_tables_in_queries() {
    let cases = [
        ("SELECT * FROM s.t", "s.t"),
        ("SELECT * FROM s . t", "s.t"),
        ("SELECT * FROM s.t x", "s.t AS x"),
        ("SELECT * FROM s.t AS x", "s.t AS x"),
        ("SELECT * FROM \"my schema\".t", "\"my schema\".t"),
        (
            "SELECT * FROM s.\"my table\" AS \"x y\"",
            "s.\"my table\" AS \"x y\"",
        ),
        ("SELECT * FROM \"s\".\"t\" x", "\"s\".\"t\" AS x"),
        (
            "SELECT * FROM a.t JOIN b.u ON t.id = u.id",
            "a.t Inner b.u ON (Eq t.id u.id)",
        ),
        (
            "SELECT * FROM a.t x INNER JOIN b.u AS y ON x.id = y.id",
            "a.t AS x Inner b.u AS y ON (Eq x.id y.id)",
        ),
        (
            "SELECT * FROM a.t LEFT JOIN b.u ON 1 = 1",
            "a.t Left b.u ON (Eq 1 1)",
        ),
        (
            "SELECT * FROM t RIGHT OUTER JOIN \"b\".u y ON 1 = 1",
            "t Right \"b\".u AS y ON (Eq 1 1)",
        ),
        (
            "SELECT * FROM a.t FULL JOIN b.u ON 1 = 1",
            "a.t Full b.u ON (Eq 1 1)",
        ),
        (
            "SELECT * FROM a.t CROSS JOIN b.u AS y",
            "a.t Cross b.u AS y",
        ),
        // In a subquery in `FROM`, and in one inside it.
        (
            "SELECT * FROM (SELECT * FROM s.t WHERE a IN (SELECT b FROM s.u)) x",
            "[s.t (In a [s.u])] AS x",
        ),
        // The contextual words are names in both parts.
        ("SELECT * FROM key.offset if", "key.offset AS if"),
        ("SELECT * FROM view.view view", "view.view AS view"),
    ];
    for (sql, expected) in cases {
        let select = select(sql);
        assert_eq!(
            render_from_item(only_item(&select)),
            expected,
            "for `{sql}`"
        );
    }

    let select = select("SELECT * FROM a.t, b.u y, c.v JOIN d.w ON 1 = 1");
    let items: Vec<_> = select.from.iter().map(render_from_item).collect();
    assert_eq!(items, ["a.t", "b.u AS y", "c.v Inner d.w ON (Eq 1 1)"]);

    // In each kind of subquery an expression holds.
    assert_shapes(&[
        (
            "EXISTS (SELECT * FROM a.v JOIN b.w AS x ON 1 = 1)",
            "(Exists [a.v Inner b.w AS x ON (Eq 1 1)])",
        ),
        ("a IN (SELECT b FROM s.u)", "(In a [s.u])"),
        (
            "a NOT IN (SELECT b FROM \"s\".u, s.v)",
            "(NotIn a [\"s\".u, s.v])",
        ),
        (
            "a = (SELECT max(b) FROM s.u AS x)",
            "(Eq a (Subquery [s.u AS x]))",
        ),
    ]);

    // The table of a column and of a `*` is the name alone, as it was.
    let sql = "SELECT t.a, t.*, x.b FROM s.t JOIN s.u AS x ON t.id = x.id WHERE t.b = 1";
    let select = self::select(sql);
    assert_eq!(render_projection(&select), ["t.a", "t.*", "x.b"]);
    assert_eq!(
        render_from_item(only_item(&select)),
        "s.t Inner s.u AS x ON (Eq t.id x.id)"
    );
    assert_eq!(render(select.selection.as_ref().unwrap()), "(Eq t.b 1)");

    // The spans of the two parts.
    let sql = "SELECT * FROM \"my s\" . t AS x";
    let select = self::select(sql);
    let TableRef::Table { name, alias } = &only_item(&select).table else {
        panic!("expected a table");
    };
    let schema = name.schema.as_ref().expect("the name has a schema");
    assert_eq!(&sql[schema.span.start..schema.span.end], "\"my s\"");
    assert_eq!(&sql[name.name.span.start..name.name.span.end], "t");
    assert!(schema.quoted && !name.name.quoted);
    assert_eq!(alias.as_ref().map(|alias| &*alias.name), Some("x"));
}

/// A schema qualifier stands on the table after `ON` in `CREATE INDEX` and
/// after `REFERENCES`, in a column's constraint and in a table's.
#[test]
fn qualified_tables_in_schema_statements() {
    assert_statements(&[
        ("CREATE INDEX i ON s.t (a)", "CreateIndex i On s.t (a)"),
        // A qualifier on each: whether they must agree is not the parser's.
        (
            "CREATE UNIQUE INDEX IF NOT EXISTS s1.i ON s2.t (a) WHERE a > 0",
            "CreateIndex Unique IfNotExists s1.i On s2.t (a) Where (Gt a 0)",
        ),
        (
            "CREATE INDEX i ON \"my schema\" . \"my table\" (a)",
            "CreateIndex i On \"my schema\".\"my table\" (a)",
        ),
        (
            "CREATE INDEX i ON key.view (a)",
            "CreateIndex i On key.view (a)",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES s.r)",
            "CreateTable t (a Integer References(s.r))",
        ),
        (
            "CREATE TABLE t (a INTEGER REFERENCES s.r (b) ON DELETE CASCADE NOT NULL)",
            "CreateTable t (a Integer References(s.r(b) OnDelete Cascade) NotNull)",
        ),
        (
            "CREATE TABLE t (a INTEGER CONSTRAINT fk REFERENCES \"s\".\"r\")",
            "CreateTable t (a Integer fk:References(\"s\".\"r\"))",
        ),
        (
            "CREATE TABLE t (a INTEGER, FOREIGN KEY (a) REFERENCES s.r)",
            "CreateTable t (a Integer | ForeignKey(a) References(s.r))",
        ),
        (
            "CREATE TABLE s.t (a INTEGER, b INTEGER, \
             FOREIGN KEY (a, b) REFERENCES \"my s\".r (c, d) ON UPDATE SET NULL)",
            "CreateTable s.t (a Integer, b Integer | \
             ForeignKey(a, b) References(\"my s\".r(c, d) OnUpdate SetNull))",
        ),
        (
            "ALTER TABLE t ADD a INTEGER REFERENCES s.r",
            "AlterTable t AddColumn (a Integer References(s.r))",
        ),
    ]);

    // The spans of the two parts.
    let sql = "CREATE INDEX i ON s . \"t\" (a)";
    let Statement::CreateIndex(create) = statement(sql) else {
        panic!("expected CREATE INDEX");
    };
    let schema = create.table.schema.expect("the table has a schema");
    assert_eq!(&sql[schema.span.start..schema.span.end], "s");
    let table = &create.table.name;
    assert_eq!(&sql[table.span.start..table.span.end], "\"t\"");
    assert_eq!(create.name.schema, None);
}

fn in_set(value: &str) -> String {
    format!("UPDATE t SET a = 1, b = {value}")
}

fn in_update_where(condition: &str) -> String {
    format!("UPDATE t SET a = 1 WHERE {condition}")
}

fn in_update_order_by(expr: &str) -> String {
    format!("UPDATE t SET a = 1 ORDER BY a, {expr} DESC LIMIT 1")
}

fn in_update_limit(count: &str) -> String {
    format!("UPDATE t SET a = 1 WHERE a LIMIT {count}")
}

fn in_update_offset(offset: &str) -> String {
    format!("UPDATE t SET a = 1 LIMIT 1 OFFSET {offset}")
}

fn in_delete_where(condition: &str) -> String {
    format!("DELETE FROM t WHERE {condition}")
}

fn in_delete_order_by(expr: &str) -> String {
    format!("DELETE FROM t WHERE a ORDER BY {expr} LIMIT 1")
}

fn in_delete_limit(count: &str) -> String {
    format!("DELETE FROM t LIMIT {count}")
}

fn in_delete_offset(offset: &str) -> String {
    format!("DELETE FROM t ORDER BY a LIMIT 1 OFFSET {offset}")
}

fn in_values(value: &str) -> String {
    format!("INSERT INTO t VALUES (1, {value})")
}

fn in_later_row(value: &str) -> String {
    format!("INSERT INTO t (a, b) VALUES (1, 2), ({value}, 3)")
}

/// The places a data statement holds an expression.
const DATA_WRAPPERS: [fn(&str) -> String; 11] = [
    in_values,
    in_later_row,
    in_set,
    in_update_where,
    in_update_order_by,
    in_update_limit,
    in_update_offset,
    in_delete_where,
    in_delete_order_by,
    in_delete_limit,
    in_delete_offset,
];

/// The limits hold in a row of `VALUES`, in a `SET` and in the `WHERE`,
/// `ORDER BY`, `LIMIT` and `OFFSET` of a write, as they do in a query's
/// `WHERE`.
#[test]
fn limits_in_data_statements() {
    assert_limits_in(&DATA_WRAPPERS);
}

#[test]
fn delete_statements() {
    assert_statements(&[
        ("DELETE FROM t", "Delete t"),
        ("delete from s.t where a = 1;", "Delete s.t Where (Eq a 1)"),
        (
            "DeLeTe FrOm \"my schema\".\"my table\"",
            "Delete \"my schema\".\"my table\"",
        ),
        ("DELETE FROM t LIMIT 10", "Delete t Limit 10"),
        (
            "DELETE FROM t ORDER BY a LIMIT 1",
            "Delete t OrderBy a Limit 1",
        ),
        (
            "DELETE FROM t WHERE a IS NULL ORDER BY a DESC, b ASC, c + 1 LIMIT 5 OFFSET :skip",
            "Delete t Where (IsNull a) OrderBy a Desc, b, (Add c 1) Limit 5 Offset :skip",
        ),
        // Any expression stands in each part.
        (
            "DELETE FROM t WHERE a IN (SELECT b FROM s.u) LIMIT (SELECT count(*) FROM r)",
            "Delete t Where (In a [s.u]) Limit (Subquery [r])",
        ),
        (
            "DELETE FROM t LIMIT ? OFFSET ?2",
            "Delete t Limit ? Offset ?2",
        ),
        // The table's own name stands before a column, as in a query.
        (
            "DELETE FROM s.t WHERE t.a = 1",
            "Delete s.t Where (Eq t.a 1)",
        ),
        // `OFFSET` is the word after a `LIMIT`'s count and a name elsewhere.
        (
            "DELETE FROM offset WHERE offset = 1 LIMIT offset OFFSET offset",
            "Delete offset Where (Eq offset 1) Limit offset Offset offset",
        ),
        (
            "DELETE FROM t LIMIT \"offset\"",
            "Delete t Limit \"offset\"",
        ),
        ("DELETE FROM view", "Delete view"),
        ("DELETE FROM \"from\"", "Delete \"from\""),
    ]);

    // The parts of the tree a shape does not show.
    let sql = "DELETE FROM s . t WHERE a ORDER BY b DESC, c LIMIT 1";
    let Statement::Delete(delete) = statement(sql) else {
        panic!("expected DELETE");
    };
    let schema = delete.table.schema.expect("the table has a schema");
    assert_eq!(&sql[schema.span.start..schema.span.end], "s");
    let table = &delete.table.name;
    assert_eq!(&sql[table.span.start..table.span.end], "t");
    let orders: Vec<_> = delete.order_by.iter().map(|item| item.order).collect();
    assert_eq!(orders, [SortOrder::Desc, SortOrder::Asc]);
    let [by_b, _] = delete.order_by.as_slice() else {
        panic!("expected two items");
    };
    assert_eq!(&sql[by_b.expr.span.start..by_b.expr.span.end], "b");
    assert_eq!(
        delete.limit.expect("the statement has a LIMIT").offset,
        None
    );

    let Statement::Delete(delete) = statement("DELETE FROM t") else {
        panic!("expected DELETE");
    };
    assert_eq!(delete.selection, None);
    assert!(delete.order_by.is_empty());
    assert_eq!(delete.limit, None);
}

#[test]
fn delete_errors() {
    assert_errors(&[
        ("DELETE", "expected `FROM`, found end of input", ""),
        // `FROM` is required.
        ("DELETE t", "expected `FROM`, found `t`", "t"),
        ("DELETE * FROM t", "expected `FROM`, found `*`", "*"),
        (
            "DELETE FROM",
            "expected a table name, found end of input",
            "",
        ),
        (
            "DELETE FROM 't'",
            "expected a table name, found `'t'`",
            "'t'",
        ),
        (
            "DELETE FROM (SELECT * FROM t) x",
            "expected a table name, found `(`",
            "(",
        ),
        ("DELETE FROM a.b.c", "expected end of input, found `.`", "."),
        // The table takes no alias, and there is one table.
        (
            "DELETE FROM t AS x",
            "expected end of input, found `AS`",
            "AS",
        ),
        ("DELETE FROM t x", "expected end of input, found `x`", "x"),
        ("DELETE FROM t, u", "expected end of input, found `,`", ","),
        (
            "DELETE FROM t WHERE",
            "expected an expression, found end of input",
            "",
        ),
        (
            "DELETE FROM t WHERE a = 1 WHERE b = 2",
            "expected end of input, found `WHERE`",
            "WHERE",
        ),
        // An `ORDER BY` needs a `LIMIT`, and so does an `OFFSET`.
        (
            "DELETE FROM t ORDER BY a",
            "expected `LIMIT`, found end of input",
            "",
        ),
        (
            "DELETE FROM t WHERE a ORDER BY b DESC;",
            "expected `LIMIT`, found `;`",
            ";",
        ),
        (
            "DELETE FROM t ORDER BY a OFFSET 1",
            "expected `LIMIT`, found `OFFSET`",
            "OFFSET",
        ),
        (
            "DELETE FROM t OFFSET 1",
            "expected end of input, found `OFFSET`",
            "OFFSET",
        ),
        (
            "DELETE FROM t ORDER a LIMIT 1",
            "expected `BY`, found `a`",
            "a",
        ),
        (
            "DELETE FROM t ORDER BY LIMIT 1",
            "expected an expression, found `LIMIT`",
            "LIMIT",
        ),
        (
            "DELETE FROM t ORDER BY a, LIMIT 1",
            "expected an expression, found `LIMIT`",
            "LIMIT",
        ),
        (
            "DELETE FROM t LIMIT",
            "expected an expression, found end of input",
            "",
        ),
        (
            "DELETE FROM t LIMIT 1, 2",
            "expected end of input, found `,`",
            ",",
        ),
        (
            "DELETE FROM t LIMIT 1 OFFSET",
            "expected an expression, found end of input",
            "",
        ),
        (
            "DELETE FROM t LIMIT 1 \"offset\" 2",
            "expected end of input, found `\"offset\"`",
            "\"offset\"",
        ),
        // The parts come in one order.
        (
            "DELETE FROM t LIMIT 1 WHERE a = 1",
            "expected end of input, found `WHERE`",
            "WHERE",
        ),
        (
            "DELETE FROM t LIMIT 1 ORDER BY a",
            "expected end of input, found `ORDER`",
            "ORDER",
        ),
        // What is left out.
        (
            "DELETE FROM t USING s",
            "expected end of input, found `USING`",
            "USING",
        ),
        (
            "DELETE FROM t RETURNING a",
            "expected end of input, found `RETURNING`",
            "RETURNING",
        ),
        (
            "TRUNCATE TABLE t",
            "expected a statement, found `TRUNCATE`",
            "TRUNCATE",
        ),
        (
            "DELETE FROM t; DELETE FROM u",
            "expected end of input, found `DELETE`",
            "DELETE",
        ),
    ]);
}

#[test]
fn update_statements() {
    assert_statements(&[
        ("UPDATE t SET a = 1", "Update t Set a = 1"),
        (
            "update s.t set a = 1, b = b + 1, \"c d\" = NULL where id = 7;",
            "Update s.t Set a = 1, b = (Add b 1), \"c d\" = NULL Where (Eq id 7)",
        ),
        (
            "UpDaTe \"my schema\".\"my table\" SeT a = 1",
            "Update \"my schema\".\"my table\" Set a = 1",
        ),
        // What follows the `=` is a whole expression.
        ("UPDATE t SET a = b = c", "Update t Set a = (Eq b c)"),
        (
            "UPDATE t SET a = b AND c OR d, e = NOT f",
            "Update t Set a = (Or (And b c) d), e = (Not f)",
        ),
        // A column set twice is not the parser's to refuse.
        ("UPDATE t SET a = 1, a = 2", "Update t Set a = 1, a = 2"),
        (
            "UPDATE t SET a = ?, b = :b, c = (SELECT max(x) FROM s), d = f(a, 1), e = t.e",
            "Update t Set a = ?, b = :b, c = (Subquery [s]), d = f(a, 1), e = t.e",
        ),
        ("UPDATE t SET a = 1 LIMIT 1", "Update t Set a = 1 Limit 1"),
        (
            "UPDATE t SET a = 1 ORDER BY b DESC LIMIT 1 OFFSET 2",
            "Update t Set a = 1 OrderBy b Desc Limit 1 Offset 2",
        ),
        (
            "UPDATE t SET a = 1 WHERE b ORDER BY c, d DESC, e ASC LIMIT 3",
            "Update t Set a = 1 Where b OrderBy c, d Desc, e Limit 3",
        ),
        // Reserved words quoted, and contextual words bare, are names.
        (
            "UPDATE \"update\" SET \"set\" = \"set\" + 1",
            "Update \"update\" Set \"set\" = (Add \"set\" 1)",
        ),
        (
            "UPDATE key SET key = key, offset = offset LIMIT offset",
            "Update key Set key = key, offset = offset Limit offset",
        ),
        ("UPDATE view SET view = 1", "Update view Set view = 1"),
    ]);

    // The parts of the tree a shape does not show.
    let sql = "UPDATE s . t SET \"a\" = 1, b = 2 + 3";
    let Statement::Update(update) = statement(sql) else {
        panic!("expected UPDATE");
    };
    let schema = update.table.schema.expect("the table has a schema");
    assert_eq!(&sql[schema.span.start..schema.span.end], "s");
    let [a, b] = update.assignments.as_slice() else {
        panic!("expected two assignments");
    };
    let ([a_column], [b_column]) = (a.columns.as_slice(), b.columns.as_slice()) else {
        panic!("expected one column each");
    };
    assert_eq!(&sql[a_column.span.start..a_column.span.end], "\"a\"");
    assert!(a_column.quoted && !b_column.quoted);
    assert_eq!(&sql[b.value.span.start..b.value.span.end], "2 + 3");
    assert_eq!(update.selection, None);
    assert!(update.order_by.is_empty());
    assert_eq!(update.limit, None);
}

#[test]
fn update_errors() {
    assert_errors(&[
        ("UPDATE", "expected a table name, found end of input", ""),
        ("UPDATE t", "expected `SET`, found end of input", ""),
        (
            "UPDATE t WHERE a = 1",
            "expected `SET`, found `WHERE`",
            "WHERE",
        ),
        (
            "UPDATE t SET",
            "expected a column name, found end of input",
            "",
        ),
        ("UPDATE t SET a", "expected `=`, found end of input", ""),
        (
            "UPDATE t SET a =",
            "expected an expression, found end of input",
            "",
        ),
        // Every list has an element and no trailing comma.
        (
            "UPDATE t SET a = 1,",
            "expected a column name, found end of input",
            "",
        ),
        (
            "UPDATE t SET a = 1, WHERE b",
            "expected a column name, found `WHERE`",
            "WHERE",
        ),
        (
            "UPDATE t SET a = 1 b = 2",
            "expected end of input, found `b`",
            "b",
        ),
        (
            "UPDATE t SET a = 1 SET b = 2",
            "expected end of input, found `SET`",
            "SET",
        ),
        // An assignment is to one name, with the token `=`.
        ("UPDATE t SET t.a = 1", "expected `=`, found `.`", "."),
        (
            "UPDATE t SET 'a' = 1",
            "expected a column name, found `'a'`",
            "'a'",
        ),
        (
            "UPDATE t SET a == 1",
            "expected an expression, found `=`",
            "=",
        ),
        (
            "UPDATE t SET a = DEFAULT",
            "expected an expression, found `DEFAULT`",
            "DEFAULT",
        ),
        // The table takes no alias, and there is one table.
        (
            "UPDATE t AS x SET a = 1",
            "expected `SET`, found `AS`",
            "AS",
        ),
        ("UPDATE t x SET a = 1", "expected `SET`, found `x`", "x"),
        ("UPDATE t, u SET a = 1", "expected `SET`, found `,`", ","),
        ("UPDATE a.b.c SET x = 1", "expected `SET`, found `.`", "."),
        (
            "UPDATE (SELECT * FROM t) SET a = 1",
            "expected a table name, found `(`",
            "(",
        ),
        // The tail, as on a `DELETE`.
        (
            "UPDATE t SET a = 1 ORDER BY b",
            "expected `LIMIT`, found end of input",
            "",
        ),
        (
            "UPDATE t SET a = 1 OFFSET 2",
            "expected end of input, found `OFFSET`",
            "OFFSET",
        ),
        (
            "UPDATE t SET a = 1 LIMIT 1 WHERE b",
            "expected end of input, found `WHERE`",
            "WHERE",
        ),
        // What is left out.
        (
            "UPDATE OR FAIL t SET a = 1",
            "expected a table name, found `OR`",
            "OR",
        ),
        (
            "UPDATE t INDEXED BY i SET a = 1",
            "expected `SET`, found `INDEXED`",
            "INDEXED",
        ),
        (
            "UPDATE t SET a = 1 FROM s",
            "expected end of input, found `FROM`",
            "FROM",
        ),
        (
            "UPDATE t SET a = 1 RETURNING a",
            "expected end of input, found `RETURNING`",
            "RETURNING",
        ),
        (
            "UPDATE t SET a = 1; UPDATE t SET a = 2",
            "expected end of input, found `UPDATE`",
            "UPDATE",
        ),
    ]);
    // An assignment to several columns: a list of one name or more, each bare, then
    // the token `=`.
    assert_errors(&[
        (
            "UPDATE t SET () = 1",
            "expected a column name, found `)`",
            ")",
        ),
        (
            "UPDATE t SET (t.a, b) = (1, 2)",
            "expected `,` or `)`, found `.`",
            ".",
        ),
        ("UPDATE t SET (a, b) 1", "expected `=`, found `1`", "1"),
        (
            "UPDATE t SET (\"a\", 'b') = (1, 2)",
            "expected a column name, found `'b'`",
            "'b'",
        ),
        (
            "UPDATE t SET (a, b,) = 1",
            "expected a column name, found `)`",
            ")",
        ),
        (
            "UPDATE t SET (a b) = (1, 2)",
            "expected `,` or `)`, found `b`",
            "b",
        ),
        (
            "UPDATE t SET (a, b) = ",
            "expected an expression, found end of input",
            "",
        ),
    ]);
}

/// `SET (a, b) = value` (`docs/sql-row-values-plan.md`, section 3): a list of names
/// and any expression, which the layer checks; `(a) = 1` is `a = 1`.
#[test]
fn assignments_to_several_columns() {
    assert_statements(&[
        (
            "UPDATE t SET (a, b) = (1, 2)",
            "Update t Set (a, b) = (Row 1 2)",
        ),
        (
            "UPDATE t SET (a, b) = (SELECT x, y FROM s)",
            "Update t Set (a, b) = (Subquery [s])",
        ),
        ("UPDATE t SET (a) = 1", "Update t Set a = 1"),
        ("UPDATE t SET (a, b) = 1", "Update t Set (a, b) = 1"),
        (
            "UPDATE t SET (a, b, c) = (b, a, c + 1)",
            "Update t Set (a, b, c) = (Row b a (Add c 1))",
        ),
        (
            "UPDATE t SET a = 1, (b, c) = (2, 3), d = 4, (e) = 5 WHERE a > 0",
            "Update t Set a = 1, (b, c) = (Row 2 3), d = 4, e = 5 Where (Gt a 0)",
        ),
        (
            "UPDATE t SET (\"a\", B) = ((1), (2, 3))",
            "Update t Set (\"a\", B) = (Row 1 (Row 2 3))",
        ),
        // The value is a whole expression: a comparison of rows, too.
        (
            "UPDATE t SET (a, b) = (1, 2) = (3, 4)",
            "Update t Set (a, b) = (Eq (Row 1 2) (Row 3 4))",
        ),
    ]);
    // `(a) = 1` is the tree of `a = 1`, but for the parenthesis in no span.
    let one = |sql: &str| match statement(sql) {
        Statement::Update(update) => update.assignments,
        other => panic!("expected UPDATE, got {other:?}"),
    };
    let (parenthesised, bare) = (one("UPDATE t SET (a) = 1"), one("UPDATE t SET  a  = 1"));
    assert_eq!(parenthesised, bare);
    // The names' spans, in order.
    let sql = "UPDATE t SET (a, \"b c\") = (1, 2)";
    let assignments = one(sql);
    let names: Vec<&str> = assignments[0]
        .columns
        .iter()
        .map(|c| &sql[c.span.start..c.span.end])
        .collect();
    assert_eq!(names, ["a", "\"b c\""]);
}

/// Each of `WHERE`, `ORDER BY`, `LIMIT` and `OFFSET` present and absent on
/// each write, in every combination: the ten the grammar allows parse, and
/// in the other six an `ORDER BY` or an `OFFSET` has no `LIMIT`.
#[test]
fn write_tails() {
    let writes = [
        ("DELETE FROM t", "Delete t"),
        ("UPDATE t SET a = 1", "Update t Set a = 1"),
    ];
    let mut parsed = 0;
    for (write, shape) in writes {
        for parts in 0..16 {
            let [selection, order, limit, offset] = [1, 2, 4, 8].map(|bit| parts & bit != 0);
            let mut sql = write.to_string();
            let mut expected = shape.to_string();
            if selection {
                sql += " WHERE b > 2";
                expected += " Where (Gt b 2)";
            }
            if order {
                sql += " ORDER BY c DESC, d";
                expected += " OrderBy c Desc, d";
            }
            if limit {
                sql += " LIMIT 3";
                expected += " Limit 3";
            }
            if offset {
                sql += " OFFSET 4";
                expected += " Offset 4";
            }
            if limit {
                assert_eq!(render_statement(&statement(&sql)), expected, "for `{sql}`");
                parsed += 1;
            } else if order {
                let found = if offset { "OFFSET" } else { "" };
                let message = if offset {
                    "expected `LIMIT`, found `OFFSET`"
                } else {
                    "expected `LIMIT`, found end of input"
                };
                assert_errors(&[(&sql, message, found)]);
            } else if offset {
                assert_errors(&[(&sql, "expected end of input, found `OFFSET`", "OFFSET")]);
            } else {
                assert_eq!(render_statement(&statement(&sql)), expected, "for `{sql}`");
                parsed += 1;
            }
        }
    }
    assert_eq!(parsed, 20);
}

#[test]
fn insert_statements() {
    assert_statements(&[
        ("INSERT INTO t VALUES (1)", "Insert t Values (1)"),
        (
            "insert into s.t (a, \"b c\") values (1, 'x'), (2, NULL);",
            "Insert s.t (a, \"b c\") Values (1, 'x'), (2, NULL)",
        ),
        (
            "InSeRt InTo \"my schema\".\"my table\" VaLuEs (1, 2, 3)",
            "Insert \"my schema\".\"my table\" Values (1, 2, 3)",
        ),
        // Each kind of expression as a value.
        (
            "INSERT INTO t (a, b, c, d, e, f) \
             VALUES (?, :n, f(1, 2), (SELECT max(x) FROM s), -1.5, x'00ff')",
            "Insert t (a, b, c, d, e, f) \
             Values (?, :n, f(1, 2), (Subquery [s]), (Negate 1.5), x'00ff')",
        ),
        (
            "INSERT INTO t VALUES (a + b * 2, CAST(c AS TEXT), TRUE AND FALSE, d IN (1, 2))",
            "Insert t Values ((Add a (Multiply b 2)), (Cast c Text), (And TRUE FALSE), \
             (In d (1 2)))",
        ),
        // Parentheses around a value are the value's.
        (
            "INSERT INTO t VALUES ((1), ((2)))",
            "Insert t Values (1, 2)",
        ),
        (
            "INSERT INTO t VALUES ((SELECT a FROM s))",
            "Insert t Values ((Subquery [s]))",
        ),
        // Nothing is checked across the statement: rows of different
        // lengths, a row longer than the column list, a column named twice,
        // a column name in a row.
        (
            "INSERT INTO t (a) VALUES (1, 2), (3), (4, 5, 6)",
            "Insert t (a) Values (1, 2), (3), (4, 5, 6)",
        ),
        (
            "INSERT INTO t (a, a) VALUES (1, 2)",
            "Insert t (a, a) Values (1, 2)",
        ),
        ("INSERT INTO t VALUES (a, t.b)", "Insert t Values (a, t.b)"),
        // From a query, which is a whole query.
        ("INSERT INTO t SELECT * FROM s", "Insert t Query [s]"),
        (
            "INSERT INTO t (a, b) SELECT x, y FROM s WHERE x > 0",
            "Insert t (a, b) Query [s (Gt x 0)]",
        ),
        (
            "INSERT INTO s.t SELECT a FROM u UNION ALL SELECT b FROM v \
             ORDER BY 1 DESC, a LIMIT 10 OFFSET 2;",
            "Insert s.t Query [u] UnionAll [v] OrderBy 1 Desc, a Limit 10 Offset 2",
        ),
        (
            "INSERT INTO t SELECT * FROM (SELECT * FROM s.u) x JOIN q.r ON 1 = 1",
            "Insert t Query [[s.u] AS x Inner q.r ON (Eq 1 1)]",
        ),
        // Reserved words quoted, and contextual words bare, are names.
        (
            "INSERT INTO \"values\" (\"into\") VALUES (\"insert\")",
            "Insert \"values\" (\"into\") Values (\"insert\")",
        ),
        (
            "INSERT INTO view (view, key) VALUES (offset, if)",
            "Insert view (view, key) Values (offset, if)",
        ),
    ]);

    // The parts of the tree a shape does not show.
    let sql = "INSERT INTO s . t (a, \"b\") VALUES (1 + 2, (3)), (4, 5)";
    let Statement::Insert(insert) = statement(sql) else {
        panic!("expected INSERT");
    };
    let schema = insert.table.schema.expect("the table has a schema");
    assert_eq!(&sql[schema.span.start..schema.span.end], "s");
    let [a, b] = insert.columns.as_slice() else {
        panic!("expected two columns");
    };
    assert_eq!(&sql[a.span.start..a.span.end], "a");
    assert!(b.quoted && !a.quoted);
    let InsertSource::Values(rows) = &insert.source else {
        panic!("expected VALUES");
    };
    let spans: Vec<Vec<_>> = rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|value| &sql[value.span.start..value.span.end])
                .collect()
        })
        .collect();
    assert_eq!(spans, [["1 + 2", "(3)"], ["4", "5"]]);

    let Statement::Insert(insert) = statement("INSERT INTO t SELECT a FROM s LIMIT 1") else {
        panic!("expected INSERT");
    };
    assert!(insert.columns.is_empty());
    let InsertSource::Query(query) = &insert.source else {
        panic!("expected a query");
    };
    assert_eq!(render_projection(&query.select), ["a"]);
    assert_eq!(describe_limit(query), Some(("1".to_string(), None)));
}

/// A `VALUES` of many rows is a plain loop: no deeper than one row.
#[test]
fn insert_of_many_rows() {
    let sql = format!(
        "INSERT INTO t (a, b) VALUES (0, 'x'){}",
        ", (1, 'y')".repeat(99_999)
    );
    let Statement::Insert(insert) = statement(&sql) else {
        panic!("expected INSERT");
    };
    let InsertSource::Values(rows) = insert.source else {
        panic!("expected VALUES");
    };
    assert_eq!(rows.len(), 100_000);
    assert!(rows.iter().all(|row| row.len() == 2));
    assert_eq!(render(&rows[0][1]), "'x'");
    assert_eq!(render(&rows[99_999][1]), "'y'");
}

#[test]
fn insert_errors() {
    let source = "expected `VALUES` or `SELECT`";
    assert_errors(&[
        ("INSERT", "expected `INTO`, found end of input", ""),
        // `INTO` is required.
        ("INSERT t VALUES (1)", "expected `INTO`, found `t`", "t"),
        (
            "INSERT INTO",
            "expected a table name, found end of input",
            "",
        ),
        (
            "INSERT INTO 't' VALUES (1)",
            "expected a table name, found `'t'`",
            "'t'",
        ),
        (
            "INSERT INTO a.b.c VALUES (1)",
            &format!("{source}, found `.`"),
            ".",
        ),
        (
            "INSERT INTO t",
            &format!("{source}, found end of input"),
            "",
        ),
        (
            "INSERT INTO t (a)",
            &format!("{source}, found end of input"),
            "",
        ),
        // The table takes no alias.
        (
            "INSERT INTO t AS x VALUES (1)",
            &format!("{source}, found `AS`"),
            "AS",
        ),
        (
            "INSERT INTO t x VALUES (1)",
            &format!("{source}, found `x`"),
            "x",
        ),
        // After the table, `(` always starts a column list.
        (
            "INSERT INTO t (SELECT * FROM s)",
            "expected a column name, found `SELECT`",
            "SELECT",
        ),
        (
            "INSERT INTO t (a) (SELECT b FROM s)",
            &format!("{source}, found `(`"),
            "(",
        ),
        // The column list holds names alone, at least one.
        (
            "INSERT INTO t (t.a) VALUES (1)",
            "expected `,` or `)`, found `.`",
            ".",
        ),
        (
            "INSERT INTO t ('a') VALUES (1)",
            "expected a column name, found `'a'`",
            "'a'",
        ),
        (
            "INSERT INTO t (a b) VALUES (1)",
            "expected `,` or `)`, found `b`",
            "b",
        ),
        // A row has at least one value, and there is at least one row.
        (
            "INSERT INTO t VALUES",
            "expected `(`, found end of input",
            "",
        ),
        ("INSERT INTO t VALUES 1", "expected `(`, found `1`", "1"),
        (
            "INSERT INTO t VALUES ()",
            "expected an expression, found `)`",
            ")",
        ),
        (
            "INSERT INTO t VALUES (1,)",
            "expected an expression, found `)`",
            ")",
        ),
        (
            "INSERT INTO t VALUES (1 2)",
            "expected `,` or `)`, found `2`",
            "2",
        ),
        (
            "INSERT INTO t VALUES (1",
            "expected `,` or `)`, found end of input",
            "",
        ),
        (
            "INSERT INTO t VALUES (1),",
            "expected `(`, found end of input",
            "",
        ),
        (
            "INSERT INTO t VALUES (1) (2)",
            "expected end of input, found `(`",
            "(",
        ),
        (
            "INSERT INTO t VALUES (1), 2",
            "expected `(`, found `2`",
            "2",
        ),
        // `VALUES` belongs to `INSERT` alone: it is not a query.
        (
            "VALUES (1)",
            "expected a statement, found `VALUES`",
            "VALUES",
        ),
        (
            "INSERT INTO t VALUES (1) UNION SELECT a FROM s",
            "expected end of input, found `UNION`",
            "UNION",
        ),
        (
            "INSERT INTO t SELECT a FROM s UNION VALUES (1)",
            "expected `SELECT`, found `VALUES`",
            "VALUES",
        ),
        (
            "SELECT * FROM (VALUES (1)) x",
            "expected `SELECT`, found `VALUES`",
            "VALUES",
        ),
        (
            "CREATE VIEW v AS VALUES (1)",
            "expected `SELECT`, found `VALUES`",
            "VALUES",
        ),
        // What is left out.
        (
            "INSERT INTO t DEFAULT VALUES",
            &format!("{source}, found `DEFAULT`"),
            "DEFAULT",
        ),
        (
            "INSERT INTO t VALUES (DEFAULT)",
            "expected an expression, found `DEFAULT`",
            "DEFAULT",
        ),
        (
            "INSERT OR REPLACE INTO t VALUES (1)",
            "expected `INTO`, found `OR`",
            "OR",
        ),
        (
            "REPLACE INTO t VALUES (1)",
            "expected a statement, found `REPLACE`",
            "REPLACE",
        ),
        (
            "INSERT INTO t VALUES (1) ON DUPLICATE KEY UPDATE a = 1",
            "expected end of input, found `ON`",
            "ON",
        ),
        (
            "INSERT INTO t VALUES (1) RETURNING a",
            "expected end of input, found `RETURNING`",
            "RETURNING",
        ),
        (
            "INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)",
            "expected end of input, found `INSERT`",
            "INSERT",
        ),
    ]);
    // An empty column list and a trailing comma: the error is at the first
    // `)`.
    assert_errors_at(&[
        (
            "INSERT INTO t () VALUES (1)",
            "expected a column name, found `)`",
            Span::new(15, 16),
        ),
        (
            "INSERT INTO t (a,) VALUES (1)",
            "expected a column name, found `)`",
            Span::new(17, 18),
        ),
        // `ON CONFLICT` is left out, after either source.
        (
            "INSERT INTO t VALUES (1) ON CONFLICT DO NOTHING",
            "expected end of input, found `ON`",
            Span::new(25, 27),
        ),
        (
            "INSERT INTO t SELECT a FROM s ON CONFLICT DO NOTHING",
            "expected end of input, found `ON`",
            Span::new(30, 32),
        ),
    ]);
}

/// A query held by a view or an `INSERT` is a top-level one: it has the
/// limits a statement's query has, no level taken by the statement around it,
/// and past them it is an error and not a stack overflow.
#[test]
fn limits_in_held_queries() {
    let holders = [
        "",
        "CREATE VIEW v AS ",
        "CREATE VIEW IF NOT EXISTS s.v (a) AS ",
        "INSERT INTO t ",
        "INSERT INTO s.t (a) ",
    ];
    for holder in holders {
        let held = |query: String| format!("{holder}{query}");
        assert_limit(16, SUBQUERIES_TOO_DEEP, |levels| {
            held(nested_in_from(levels, "SELECT * FROM t"))
        });
        assert_limit(16, SUBQUERIES_TOO_DEEP, |levels| {
            held(in_where(&nested_exists(levels, "1")))
        });
        assert_limit(16, SUBQUERIES_TOO_DEEP, |levels| {
            held(in_where(&nested_quantified(levels, "1")))
        });
        assert_limit(MAX_HEIGHT - 1, TOO_DEEP, |count| {
            held(in_where(&quantified_chain(count)))
        });
        assert_limit(63, TOO_DEEP, |depth| {
            held(in_where(&parenthesised(depth, "1")))
        });
        assert_limit(31, TOO_DEEP, |depth| {
            held(in_where(&wrapped("f(", ")", depth, "1")))
        });
        assert_limit(MAX_HEIGHT - 1, TOO_DEEP, |operators| {
            held(in_where(&chain(operators)))
        });
        // Rows nested through their last elements, and a row of the tallest element.
        assert_limit(31, TOO_DEEP, |depth| {
            held(in_where(&wrapped("(1, ", ")", depth, "1")))
        });
        assert_limit(MAX_HEIGHT - 2, TOO_DEEP, |operators| {
            held(in_where(&format!("(1, {})", chain(operators))))
        });
        // The tail of the held query counts too.
        assert_limit(MAX_HEIGHT - 1, TOO_DEEP, |operators| {
            held(format!("SELECT * FROM t ORDER BY {}", chain(operators)))
        });
        assert_limit(MAX_HEIGHT - 1, TOO_DEEP, |operators| {
            held(format!(
                "SELECT * FROM t LIMIT 1 OFFSET {}",
                chain(operators)
            ))
        });
        // A subquery in `FROM` takes two levels of expression depth, as in
        // a statement's query.
        assert_limit(31, TOO_DEEP, |depth| {
            let innermost = format!("SELECT {}1 FROM t", "NOT ".repeat(depth));
            held(nested_in_from(16, &innermost))
        });
    }
}
