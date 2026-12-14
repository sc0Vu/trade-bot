//! Adds `strategy_state.fills_mark`: the highest `trades.id` whose fill
//! the strategy had been given when that state was saved. A restart hands
//! the strategy every trade recorded after it (booked at the last exit, in
//! a settle the run didn't finish, or by this start's reconcile), so the
//! restored state never misses a fill nor sees one twice. NULL for states
//! saved before this migration and by runs without books.

use sea_orm_migration::{prelude::*, schema::*};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(StrategyState::Table)
                    .add_column(big_integer_null(StrategyState::FillsMark))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(StrategyState::Table)
                    .drop_column(StrategyState::FillsMark)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum StrategyState {
    Table,
    FillsMark,
}
