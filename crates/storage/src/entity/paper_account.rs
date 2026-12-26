//! `paper_account`: a persisted paper run's broker state (migration 9).

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "paper_account")]
pub struct Model {
    /// Always `account`: one paper account per database.
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: String,
    /// JSON, as the paper broker exported it (money as strings).
    pub state: String,
    /// Time of the event it was written at, ms since the Unix epoch.
    pub updated_at: i64,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
