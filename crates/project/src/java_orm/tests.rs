use super::*;
use anyhow::{Context as _, Result, ensure};
use gpui::{Entity, TestAppContext};

fn sample_site(path: &Path, line: u32) -> Site {
    Site {
        path: path.into(),
        module: "domain".into(),
        range: Range::new(Position::new(line, 1), Position::new(line, 8)),
    }
}

#[test]
fn navigation_prefers_the_statement_and_refuses_partial_or_ambiguous_hits() {
    let method = sample_site(Path::new("CustomerMapper.java"), 10);
    let statement = sample_site(Path::new("CustomerMapper.xml"), 4);
    let parameter = sample_site(Path::new("CustomerMapper.xml"), 6);
    let row = |kind, primary| Row {
        kind,
        title: "findOne".into(),
        detail: "customer".into(),
        sql: None,
        confidence: Confidence::Confirmed,
        primary,
        targets: vec![method.clone()],
        table: None,
    };
    let mut index = OrmIndex::new(
        "test".into(),
        vec![
            row(Kind::Parameter, parameter),
            row(Kind::Statement, statement.clone()),
        ],
        false,
        None,
    );
    let at = || method.range.start;
    assert_eq!(
        index.counterparts(&method.path, at()),
        vec![statement.clone()]
    );
    assert_eq!(
        index.counterparts(&statement.path, statement.range.start),
        vec![method.clone()]
    );
    assert!(index.at(&method.path, method.range.end).is_empty());
    index.incomplete = true;
    assert!(index.counterparts(&method.path, at()).is_empty());
    index.incomplete = false;
    index.rows.last_mut().expect("statement").confidence = Confidence::Ambiguous;
    assert!(index.counterparts(&method.path, at()).is_empty());
}

#[test]
fn searches_include_column_names_without_disclosing_sql_in_debug() {
    let path = PathBuf::from("User.java");
    let rows = (0..20000)
        .map(|id| Row {
            kind: Kind::Attribute,
            title: format!("entry{id}"),
            detail: "".to_owned(),
            sql: Some("synthetic local query".to_owned()),
            confidence: Confidence::Confirmed,
            primary: sample_site(&path, id),
            targets: Vec::new(),
            table: Some(Table {
                name: "people".into(),
                catalog: None,
                schema: None,
                column: Some(format!("record_{id}")),
                explicit: true,
            }),
        })
        .collect();
    let index = OrmIndex::synthetic(rows);
    let start = std::time::Instant::now();
    assert_eq!(
        index.search("people record_19995", Some(Kind::Attribute)),
        [19995]
    );
    assert_eq!(index.at(&path, Position::new(19995, 2)), [19995]);
    println!("20k rows lookup and search: {:?}", start.elapsed());
    assert!(!format!("{index:?}").contains("synthetic"));
}

#[cfg(target_os = "macos")]
#[gpui::test]
#[ignore = "requires the isolated T16 JDT and framework fixture"]
async fn real_project(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let folder = PathBuf::from(std::env::var_os("LUMA_T16_REAL").expect("Isolated T16 folder"));
    assert!(
        folder
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("luma-t16-"))
    );
    assert_eq!(paths::home_dir(), &folder.join("home"));
    let (project, tree, server) = crate::debugger::java::integration::isolated_project(&folder, cx)
        .await
        .expect("JDT import");
    let result = verify(&folder.join("reactor"), &project, tree, cx).await;
    if let Some(stop) = server.shutdown() {
        stop.await.expect("JDT shutdown");
    }
    println!("Closed the isolated Java server");
    result.expect("integration failed");
}

#[cfg(target_os = "macos")]
async fn verify(
    root: &Path,
    project: &Entity<Project>,
    tree: WorktreeId,
    cx: &mut TestAppContext,
) -> Result<()> {
    use crate::trusted_worktrees::{PathTrust, TrustedWorktrees};
    let domain = root.join("domain/src/main/java/com/example/crm");
    let customer = domain.join("Customer.java");
    let mapper = domain.join("CustomerMapper.java");
    let xml = root.join("persistence/src/main/resources/mappers/CustomerMapper.xml");
    let repository =
        root.join("persistence/src/main/java/com/example/store/CustomerRepository.java");
    let hidden = root.join("shadow/src/main/java/com/example/shadow/Customer.java");
    let load = |path: &Path, cx: &mut TestAppContext| {
        project.update(cx, |project, cx| project.java_orm(path.to_owned(), cx))
    };
    let start = std::time::Instant::now();
    let first = load(&mapper, cx).await?;
    println!(
        "T16 rows {} partial {} elapsed {} ms",
        first.rows.len(),
        first.incomplete,
        start.elapsed().as_millis()
    );
    for kind in [
        Kind::Entity,
        Kind::Attribute,
        Kind::Relation,
        Kind::Repository,
        Kind::Derived,
        Kind::Jpql,
        Kind::Native,
        Kind::Mapper,
        Kind::Statement,
        Kind::ResultMap,
        Kind::Parameter,
        Kind::Hibernate,
    ] {
        let count = first.rows.iter().filter(|row| row.kind == kind).count();
        println!("T16 {kind:?} {count}");
        ensure!(count > 0, "Missing {kind:?}");
    }
    ensure!(!first.incomplete, "Partial mappings");
    ensure!(
        first
            .rows
            .iter()
            .all(|row| row.primary.path != hidden
                && row.targets.iter().all(|site| site.path != hidden)),
        "Unrelated same-name entity"
    );
    let row = |kind: Kind, title: &str| {
        first
            .rows
            .iter()
            .find(|r| r.kind == kind && r.title.ends_with(title))
            .with_context(|| format!("Missing mapping {title}"))
    };
    let entity = row(Kind::Entity, "Customer")?;
    ensure!(
        entity.primary.path == customer
            && entity.table.as_ref().is_some_and(|t| t.name == "customers"),
        "Customer table"
    );
    let attr = row(Kind::Attribute, "Customer.id")?;
    ensure!(
        attr.detail.contains("IDENTITY")
            && attr
                .table
                .as_ref()
                .is_some_and(|t| t.column.as_deref() == Some("customer_id")),
        "Identifier generation"
    );
    ensure!(
        !first.rows.iter().any(|r| r.title == "Customer.display"),
        "Transient column"
    );
    for relationship in ["OneToMany", "OneToOne", "ManyToMany", "ManyToOne"] {
        ensure!(
            first.rows.iter().any(|r| r.kind == Kind::Relation
                && r.detail.starts_with(relationship)
                && !r.targets.is_empty()),
            "Missing {relationship}"
        );
    }
    ensure!(
        row(Kind::Relation, "Customer.organization")?
            .table
            .as_ref()
            .is_some_and(|t| t.column.as_deref() == Some("organization_id")),
        "Join column"
    );
    let repo = row(Kind::Repository, "CustomerRepository")?;
    ensure!(
        repo.primary.path == repository
            && repo.targets.len() == 1
            && repo.targets.first().is_some_and(|s| s.path == customer),
        "Incorrect domain binding"
    );
    ensure!(
        row(Kind::Repository, "AccountRepository")?
            .detail
            .ends_with(".Account"),
        "Direct CrudRepository"
    );
    let derived = row(Kind::Derived, "OrderByIdDesc")?;
    ensure!(
        derived.detail.contains("organization.name") && derived.targets.len() == 4,
        "Derived property paths"
    );
    let jpql = row(Kind::Jpql, "byLogin")?;
    ensure!(
        jpql.sql.as_ref().is_some_and(|s| s.contains("c.login")) && jpql.targets.len() >= 2,
        "JPQL field"
    );
    let native = row(Kind::Native, "nativeLogin")?;
    ensure!(
        native
            .sql
            .as_ref()
            .is_some_and(|s| s.contains("login_name"))
            && native.table.as_ref().is_some_and(|t| t.name == "customers"),
        "Native SQL"
    );
    let legacy = row(Kind::Hibernate, "LegacyRecord")?;
    ensure!(
        legacy
            .table
            .as_ref()
            .is_some_and(|t| t.name == "legacy_records")
            && legacy
                .targets
                .first()
                .is_some_and(|s| s.path == domain.join("LegacyRecord.java")),
        "Legacy XML"
    );
    println!(
        "T16 verified entities, joins, generic repositories, derived fields, JPQL, SQL and HBM"
    );
    let statement = row(Kind::Statement, ".findOne")?;
    ensure!(
        statement.primary.path == xml
            && statement
                .sql
                .as_ref()
                .is_some_and(|s| s.contains("login_name") && s.contains("customer_id")),
        "Mapper SQL"
    );
    let [method] = statement.targets.as_slice() else {
        anyhow::bail!("Not a unique mapper method")
    };
    ensure!(method.path == mapper, "Mapper namespace");
    ensure!(
        row(Kind::Parameter, "customerId")?.targets.contains(method),
        "Parameter binding"
    );
    ensure!(
        row(Kind::ResultMap, "login")?
            .targets
            .iter()
            .any(|s| s.path == customer),
        "Result map property"
    );
    let next = first.counterparts(&mapper, method.range.start);
    ensure!(
        next == [statement.primary.clone()],
        "Ambiguous forward navigation"
    );
    let jump = project
        .update(cx, |p, cx| {
            p.open_orm_location(&first, &statement.primary, cx)
        })
        .await?;
    ensure!(
        jump.buffer
            .read_with(cx, |b, _| b.text_for_range(jump.range).collect::<String>())
            == "findOne",
        "Incorrect XML selection"
    );
    let second = load(&xml, cx).await?;
    let back = second.counterparts(&xml, statement.primary.range.start);
    ensure!(
        back.as_slice() == std::slice::from_ref(method),
        "Ambiguous reverse navigation"
    );
    let java = project
        .update(cx, |p, cx| p.open_orm_location(&second, method, cx))
        .await?;
    ensure!(
        java.buffer
            .read_with(cx, |b, _| b.text_for_range(java.range).collect::<String>())
            == "findOne",
        "Incorrect method selection"
    );
    println!(
        "T16 JDT worktree exact Java to XML and XML to Java selections, parameters and result columns"
    );
    jump.buffer
        .update(cx, |b, cx| b.set_text("<!-- unsaved fixture -->", cx));
    ensure!(
        !project.read_with(cx, |p, cx| p.orm_current(&second, cx)),
        "Stale report"
    );
    ensure!(load(&xml, cx).await.is_err(), "Dirty XML was accepted");
    let archive = load(&hidden, cx).await?;
    ensure!(
        archive.rows.iter().any(|r| r
            .table
            .as_ref()
            .is_some_and(|t| t.name == "archived_customers"))
            && !archive.rows.iter().any(|r| r.primary.path == customer),
        "Shadow isolation"
    );
    let store = project.read_with(cx, |p, _| p.worktree_store().downgrade());
    let trust = cx
        .read(TrustedWorktrees::try_get_global)
        .context("Missing trust")?;
    trust.update(cx, |trust, cx| {
        trust.restrict(
            store,
            collections::HashSet::from_iter([PathTrust::Worktree(tree)]),
            cx,
        )
    });
    ensure!(
        load(&mapper, cx).await.is_err()
            && !project.read_with(cx, |p, cx| p.orm_current(&archive, cx)),
        "Trust revocation"
    );
    println!("T16 dirty source rejected and unrelated module isolated, access revoked");
    Ok(())
}
