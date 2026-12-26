//! Creates `paper_account`: the durable state of a persisted local paper
//! run's broker (`[paper] persist`) that the trade log can't give back on
//! its own: the cash or futures wallet, isolated margins, last prices, the
//! margin terms in force and the instruments the fills were booked with.
//! One row (id `account`), JSON text with every money value a string
//! (invariant 1), rewritten in the same transaction as the fills it
//! reflects, so the row and the trade log never describe different
//! moments.

use sea_orm_migration::{prelude::*, schema::*};

const ID_LEN: u32 = 16;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(PaperAccount::Table)
                    .if_not_exists()
                    .col(string_len(PaperAccount::Id, ID_LEN).primary_key())
                    .col(text(PaperAccount::State))
                    .col(big_integer(PaperAccount::UpdatedAt))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(PaperAccount::Table).to_owned())
            .await
    }
}

#[derive(DeriveIden)]
enum PaperAccount {
    Table,
    Id,
    State,
    UpdatedAt,
}
