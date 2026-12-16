//! `splits`: stock splits applied to the holdings.

use crate::decimal::DbDecimal;
use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "splits")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    /// `venue:SYMBOL`.
    pub instrument: String,
    /// Units after per unit before.
    pub ratio: DbDecimal,
    /// When it took effect, ms since the Unix epoch; unique per instrument.
    pub at: i64,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
