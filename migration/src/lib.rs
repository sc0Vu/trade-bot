//! SeaORM schema migrations, run via `sea-orm-cli migrate up|down|fresh`.
//!
//! Every schema change is a migration; the live database is never
//! hand-edited. Migrations must run unchanged on SQLite and MySQL, since
//! switching `db.url` is the whole MySQL story.
//!
//! Money columns are exact decimal TEXT, never `DECIMAL`: on SQLite, SeaORM
//! creates `DECIMAL` as `real(p,s)` and reads it back through `f64`, which
//! breaks invariant 1. TEXT round-trips exactly on every backend.

pub use sea_orm_migration::prelude::*;

mod m20261022_000001_create_trades_and_holdings;
mod m20261022_000002_create_orders_and_venue_trade_ids;
mod m20261022_000003_add_trade_fee_value;
mod m20261023_000004_create_strategy_state;
mod m20261026_000005_add_trade_client_order_id;
mod m20261118_000006_create_funding;
mod m20261214_000007_add_strategy_state_fills_mark;
mod m20261216_000008_create_splits;
mod m20261226_000009_create_paper_account;

/// Ordered list of every migration. Append only; never edit or reorder one
/// that has shipped.
pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20261022_000001_create_trades_and_holdings::Migration),
            Box::new(m20261022_000002_create_orders_and_venue_trade_ids::Migration),
            Box::new(m20261022_000003_add_trade_fee_value::Migration),
            Box::new(m20261023_000004_create_strategy_state::Migration),
            Box::new(m20261026_000005_add_trade_client_order_id::Migration),
            Box::new(m20261118_000006_create_funding::Migration),
            Box::new(m20261214_000007_add_strategy_state_fills_mark::Migration),
            Box::new(m20261216_000008_create_splits::Migration),
            Box::new(m20261226_000009_create_paper_account::Migration),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm_migration::sea_orm::Database;

    #[tokio::test]
    async fn up_creates_tables_and_down_removes_them() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let schema = SchemaManager::new(&db);

        Migrator::up(&db, None).await.unwrap();
        assert!(schema.has_table("trades").await.unwrap());
        assert!(schema.has_table("holdings").await.unwrap());
        assert!(schema.has_table("orders").await.unwrap());
        assert!(schema.has_table("bot_meta").await.unwrap());
        assert!(schema.has_column("trades", "venue_trade_id").await.unwrap());
        assert!(schema.has_column("trades", "fee_value").await.unwrap());
        assert!(schema.has_table("strategy_state").await.unwrap());
        assert!(
            schema
                .has_column("strategy_state", "fills_mark")
                .await
                .unwrap()
        );
        assert!(schema.has_table("funding").await.unwrap());
        assert!(
            schema
                .has_index("funding", "idx_funding_venue_id")
                .await
                .unwrap()
        );
        assert!(
            schema
                .has_column("trades", "client_order_id")
                .await
                .unwrap()
        );
        for (table, index) in [
            ("trades", "idx_trades_instrument_ts"),
            ("trades", "idx_trades_venue_trade_id"),
            ("orders", "idx_orders_status"),
            ("trades", "idx_trades_client_order_id"),
        ] {
            assert!(schema.has_index(table, index).await.unwrap(), "{index}");
        }

        assert!(
            schema
                .has_index("splits", "idx_splits_instrument_at")
                .await
                .unwrap()
        );
        assert!(schema.has_table("paper_account").await.unwrap());
        Migrator::down(&db, Some(1)).await.unwrap();
        assert!(!schema.has_table("paper_account").await.unwrap());
        Migrator::down(&db, Some(1)).await.unwrap();
        assert!(!schema.has_table("splits").await.unwrap());
        Migrator::down(&db, Some(1)).await.unwrap();
        assert!(
            !schema
                .has_column("strategy_state", "fills_mark")
                .await
                .unwrap()
        );
        assert!(schema.has_table("strategy_state").await.unwrap());
        Migrator::down(&db, Some(1)).await.unwrap();
        assert!(!schema.has_table("funding").await.unwrap());
        Migrator::down(&db, Some(1)).await.unwrap();
        assert!(
            !schema
                .has_column("trades", "client_order_id")
                .await
                .unwrap()
        );
        assert!(schema.has_column("trades", "venue_trade_id").await.unwrap());
        Migrator::down(&db, Some(1)).await.unwrap();
        assert!(!schema.has_table("strategy_state").await.unwrap());
        Migrator::down(&db, Some(1)).await.unwrap();
        assert!(!schema.has_column("trades", "fee_value").await.unwrap());
        // Rolling back the second migration too restores the first's schema.
        Migrator::down(&db, Some(1)).await.unwrap();
        assert!(!schema.has_table("orders").await.unwrap());
        assert!(!schema.has_column("trades", "venue_trade_id").await.unwrap());
        assert!(schema.has_table("trades").await.unwrap());
        Migrator::up(&db, None).await.unwrap();

        Migrator::down(&db, None).await.unwrap();
        assert!(!schema.has_table("trades").await.unwrap());
        assert!(!schema.has_table("holdings").await.unwrap());
    }
}
