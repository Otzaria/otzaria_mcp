//! Schema 8 adds `book.leadsShelf`: books the app lists before their shelf's subcategories.
use crate::fixture_tests::{fixture_db, fixture_db_with};

#[test]
fn leading_books_come_first_and_are_marked() {
    let db = fixture_db_with(|conn| {
        conn.execute_batch(
            "ALTER TABLE book ADD COLUMN leadsShelf INTEGER NOT NULL DEFAULT 0;
             UPDATE book SET leadsShelf = 1 WHERE id = 3;
             UPDATE schema_meta SET value = '8' WHERE key = 'db_schema_version';",
        )
        .unwrap();
    });
    assert_eq!(db.db_schema_version(), Some(8));
    assert!(db.caps.book_leads_shelf);
    let view = db.browse_categories(Some(2), None, 10).unwrap();
    let order: Vec<_> = view
        .books
        .iter()
        .map(|b| (b.book_id, b.leads_shelf))
        .collect();
    assert_eq!(order, [(3, true), (1, false), (2, false)]);
    // A short page keeps the leading books, not the first by orderIndex.
    let page = db.browse_categories(Some(2), None, 1).unwrap();
    assert_eq!(page.books[0].book_id, 3);
    let json = serde_json::to_value(&view.books).unwrap();
    assert_eq!(json[0]["leads_shelf"], true);
    assert!(json[1].get("leads_shelf").is_none());
}

#[test]
fn older_schemas_without_the_column_keep_the_catalogue_order() {
    let db = fixture_db();
    assert!(!db.caps.book_leads_shelf);
    let view = db.browse_categories(Some(2), None, 10).unwrap();
    let ids: Vec<_> = view.books.iter().map(|b| b.book_id).collect();
    assert_eq!(ids, [1, 2, 3]);
    assert!(view.books.iter().all(|b| !b.leads_shelf));
}
