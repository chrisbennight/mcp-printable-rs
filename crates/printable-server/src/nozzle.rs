//! The two nozzles of a dual-nozzle printer. OrcaSlicer and Bambuddy number
//! them differently, so both numberings are converted here.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Nozzle {
    Left,
    Right,
}

impl Nozzle {
    /// OrcaSlicer's `filament_map` value: 1 is left, 2 is right.
    pub fn orca(self) -> u8 {
        match self {
            Self::Left => 1,
            Self::Right => 2,
        }
    }

    pub fn from_orca(value: &str) -> Option<Self> {
        match value.trim() {
            "1" => Some(Self::Left),
            "2" => Some(Self::Right),
            _ => None,
        }
    }

    /// Bambuddy's extruder and nozzle ids: 0 is right, 1 is left.
    pub fn from_bambuddy(id: i64) -> Option<Self> {
        match id {
            0 => Some(Self::Right),
            1 => Some(Self::Left),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_tool_numbers_the_nozzles_differently() {
        assert_eq!((Nozzle::Left.orca(), Nozzle::Right.orca()), (1, 2));
        assert_eq!(Nozzle::from_orca("1"), Some(Nozzle::Left));
        assert_eq!(Nozzle::from_orca("2"), Some(Nozzle::Right));
        assert_eq!(Nozzle::from_orca("0"), None);
        assert_eq!(Nozzle::from_bambuddy(1), Some(Nozzle::Left));
        assert_eq!(Nozzle::from_bambuddy(0), Some(Nozzle::Right));
        assert_eq!(Nozzle::from_bambuddy(2), None);
    }
}
