//! Creates `splits`: stock splits applied to the books, one row per
//! instrument and split time, so a split is never applied twice (a run
//! that starts after one books it before checking the account; the live
//! feed delivers it again). The ratio is exact decimal TEXT like money.

use sea_orm_migration::{prelude::*, schema::*};

const RATIO_LEN: u32 = 40;
const INSTRUMENT_LEN: u32 = 65;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(Splits::Table)
                    .if_not_exists()
                    .col(big_pk_auto(Splits::Id))
                    .col(string_len(Splits::Instrument, INSTRUMENT_LEN))
                    .col(string_len(Splits::Ratio, RATIO_LEN))
                    .col(big_integer(Splits::At))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_splits_instrument_at")
                    .table(Splits::Table)
                    .col(Splits::Instrument)
                    .col(Splits::At)
                    .unique()
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(Splits::Table).to_owned())
            .await
    }
}

#[derive(DeriveIden)]
enum Splits {
    Table,
    Id,
    Instrument,
    Ratio,
    At,
}
