use serde::{Serialize, Deserialize};

use crate::{auth::Role, error::AppError};

// states for order lifecycle
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OrderStatus {
    Placed,
    Accepted,
    Ready,
    PickedUp,
    Delivered,
    Cancelled
}

impl OrderStatus
{
    pub fn as_str(&self) -> &'static str
    {
        match self {
            Self::Placed => "PLACED",
            Self::Accepted => "ACCEPTED",
            Self::Ready => "READY",
            Self::PickedUp => "PICKED_UP",
            Self::Delivered => "DELIVERED",
            Self::Cancelled => "CANCELLED"
        }
    }

    pub fn parse(str: &str) -> Result<Self, AppError>
    {
        match str {
            "PLACED" => Ok(Self::Placed),
            "ACCEPTED" => Ok(Self::Accepted),
            "READY" => Ok(Self::Ready),
            "PICKED_UP" => Ok(Self::PickedUp),
            "DELIVERED" => Ok(Self::Delivered),
            "CANCELLED" => Ok(Self::Cancelled),
            _ => Err(AppError::Internal("illegal state transition".to_string())),
        }
    }
}

pub fn allowed_roles(from: OrderStatus, to: OrderStatus) -> &'static [Role]
{
    match (from, to) {
        (OrderStatus::Placed, OrderStatus::Accepted) => &[Role::Restaurant, Role::Admin],
        (OrderStatus::Accepted, OrderStatus::Ready) => &[Role::Restaurant, Role::Admin],
        (OrderStatus::Ready, OrderStatus::PickedUp) => &[Role::Rider, Role::Admin],
        (OrderStatus::PickedUp, OrderStatus::Delivered) => &[Role::Rider, Role::Admin],
        (OrderStatus::Placed, OrderStatus::Cancelled) => &[Role::Restaurant, Role::Customer, Role::Admin],
        (OrderStatus::Accepted, OrderStatus::Cancelled) => &[Role::Restaurant, Role::Customer, Role::Admin],
        (OrderStatus::Ready, OrderStatus::Cancelled) => &[Role::Admin],
        (OrderStatus::PickedUp, OrderStatus::Cancelled) => &[Role::Admin],
        _ => &[]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Role::{self, *};
    use OrderStatus::*;

    const ALL: [OrderStatus; 6] = [Placed, Accepted, Ready, PickedUp, Delivered, Cancelled];

    // The spec, written as data, separate from the `match` in allowed_roles.
    const LEGAL: &[(OrderStatus, OrderStatus, &[Role])] = &[
        (Placed, Accepted, &[Restaurant, Admin]),
        (Accepted, Ready, &[Restaurant, Admin]),
        (Ready, PickedUp, &[Rider, Admin]),
        (PickedUp, Delivered, &[Rider, Admin]),
        (Placed, Cancelled, &[Customer, Restaurant, Admin]),
        (Accepted, Cancelled, &[Customer, Restaurant, Admin]),
        (Ready, Cancelled, &[Admin]),
        (PickedUp, Cancelled, &[Admin]),
    ];

    // Compare role lists without caring about their order.
    fn sorted(roles: &[Role]) -> Vec<&'static str> {
        let mut v: Vec<_> = roles.iter().map(|r| r.as_str()).collect();
        v.sort_unstable();
        v
    }

    fn expected(from: OrderStatus, to: OrderStatus) -> &'static [Role] {
        LEGAL
            .iter()
            .find(|(f, t, _)| *f == from && *t == to)
            .map(|(_, _, roles)| *roles)
            .unwrap_or(&[])
    }

    #[test]
    fn every_pair_matches_the_rule_table() {
        for from in ALL {
            for to in ALL {
                assert_eq!(
                    sorted(allowed_roles(from, to)),
                    sorted(expected(from, to)),
                    "{from:?} -> {to:?}"
                );
            }
        }
    }

    #[test]
    fn final_states_have_no_exits() {
        for from in [Delivered, Cancelled] {
            for to in ALL {
                assert!(allowed_roles(from, to).is_empty(), "{from:?} -> {to:?}");
            }
        }
    }

    #[test]
    fn no_staying_in_place() {
        for s in ALL {
            assert!(allowed_roles(s, s).is_empty(), "{s:?} -> {s:?}");
        }
    }

    #[test]
    fn no_skipping_steps() {
        for (from, to) in [(Placed, Ready), (Placed, PickedUp), (Placed, Delivered), (Accepted, PickedUp), (Ready, Delivered)] {
            assert!(allowed_roles(from, to).is_empty(), "{from:?} -> {to:?}");
        }
    }

    #[test]
    fn no_going_back() {
        for (from, to) in [(Accepted, Placed), (Ready, Accepted), (PickedUp, Ready), (Delivered, PickedUp)] {
            assert!(allowed_roles(from, to).is_empty(), "{from:?} -> {to:?}");
        }
    }

    #[test]
    fn customer_can_cancel_only_before_pickup() {
        assert!(allowed_roles(Placed, Cancelled).contains(&Customer));
        assert!(allowed_roles(Accepted, Cancelled).contains(&Customer));
        assert!(!allowed_roles(Ready, Cancelled).contains(&Customer));
        assert!(!allowed_roles(PickedUp, Cancelled).contains(&Customer));
    }

    #[test]
    fn only_riders_pick_up_and_deliver() {
        for (from, to) in [(Ready, PickedUp), (PickedUp, Delivered)] {
            let roles = allowed_roles(from, to);
            assert!(roles.contains(&Rider));
            assert!(!roles.contains(&Restaurant));
            assert!(!roles.contains(&Customer));
        }
    }

    #[test]
    fn as_str_and_parse_round_trip() {
        for s in ALL {
            assert_eq!(OrderStatus::parse(s.as_str()).unwrap(), s);
        }
        assert!(OrderStatus::parse("SHIPPED").is_err());
    }

    #[test]
    fn json_names_match_db_names() {
        for s in ALL {
            assert_eq!(serde_json::to_string(&s).unwrap(), format!("\"{}\"", s.as_str()));
        }
    }
}
