//! SeaORM entities. Crate-private: callers use the repository traits.
//! Column layout must match `migration/`.

pub(crate) mod funding;
pub(crate) mod holding;
pub(crate) mod meta;
pub(crate) mod order;
pub(crate) mod paper_account;
pub(crate) mod split;
pub(crate) mod strategy_state;
pub(crate) mod trade;
