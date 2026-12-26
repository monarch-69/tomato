use serde::{Deserialize,Serialize};
use validator::{Validate, ValidationError};
use rust_decimal::Decimal;
use uuid::Uuid;

use crate::{geo::LatLng, state::OrderStatus};

// Request body of POST /api/orders
#[derive(Clone, Deserialize, Serialize, Validate)]
pub struct Item {
    #[validate(length(min = 1, max = 100))]
    pub name: String,
    #[validate(custom(function = "validate_price"))]
    pub price: Decimal,
    #[validate(range(min = 1, max = 50))]
    pub qty: u16,
}

#[derive(Deserialize, Serialize, Validate)]
pub struct Order {
    pub restaurant_id: Uuid,
    #[validate(length(min = 1, max = 50), nested)]
    pub items: Vec<Item>,
    #[validate(nested)]
    pub dropoff: Option<LatLng>
}

fn validate_price(price: &Decimal) -> Result<(), ValidationError>
{
    if *price <= Decimal::ZERO {
        return Err(ValidationError::new("price_must_be_positive"))
    }

    Ok(())
}

// Request body of POST /api/orders/:id/status, e.g. {"status":"ACCEPTED"}
#[derive(Debug, Deserialize)]
pub struct StatusReq {
    pub status: OrderStatus,
}

// Body of POST /api/payments/webhook
#[derive(Debug, Deserialize)]
pub struct PaymentEvent {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub data: PaymentData,
}

#[derive(Debug, Deserialize)]
pub struct PaymentData {
    pub order_id: Uuid,
    pub amount: Decimal,
}

// One order as stored, and as returned by every order endpoint
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct OrderRow {
    pub id: Uuid,
    pub customer_id: Uuid,
    pub restaurant_id: Uuid,
    pub rider_id: Option<Uuid>,
    pub status: String,
    pub payment_status: String,
    pub items: sqlx::types::Json<serde_json::Value>,
    pub total: Decimal,
    #[serde(skip_serializing)]
    pub request_hash: String,
}
