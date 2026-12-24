//! Wire protocol between the Rust core and the Electron host (described in
//! docs/architecture.md).

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::input_guard::{
    Action, BatchOutcome, BatchReport, Modifiers, MouseButton, Point, TripReason,
};
use crate::{Error, Result};

const MAX_WAIT_MS: u64 = 60_000;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PointDto {
    x: f64,
    y: f64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ModifiersDto {
    shift: bool,
    control: bool,
    alt: bool,
    meta: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ButtonDto {
    #[default]
    Left,
    Right,
    Middle,
}

fn one() -> u8 {
    1
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum ActionDto {
    Move {
        x: f64,
        y: f64,
    },
    Click {
        x: f64,
        y: f64,
        #[serde(default)]
        button: ButtonDto,
        #[serde(default = "one")]
        count: u8,
    },
    Drag {
        from: PointDto,
        to: PointDto,
        #[serde(default)]
        button: ButtonDto,
    },
    Scroll {
        x: f64,
        y: f64,
        #[serde(default)]
        dx: i32,
        #[serde(default)]
        dy: i32,
    },
    Key {
        key: String,
        #[serde(default)]
        modifiers: ModifiersDto,
    },
    Type {
        text: String,
    },
    Wait {
        ms: u64,
    },
}

#[derive(Debug, Serialize)]
struct ReportDto<'a> {
    executed: usize,
    total: usize,
    outcome: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<&'static str>,
}

/// Maps a wire-format mouse button to its core type.
impl From<ButtonDto> for MouseButton {
    fn from(dto: ButtonDto) -> Self {
        match dto {
            ButtonDto::Left => MouseButton::Left,
            ButtonDto::Right => MouseButton::Right,
            ButtonDto::Middle => MouseButton::Middle,
        }
    }
}

/// Maps wire-format modifiers to the core type.
impl From<ModifiersDto> for Modifiers {
    fn from(dto: ModifiersDto) -> Self {
        Modifiers {
            shift: dto.shift,
            control: dto.control,
            alt: dto.alt,
            meta: dto.meta,
        }
    }
}

/// Maps a wire-format point to the core type.
impl From<PointDto> for Point {
    fn from(dto: PointDto) -> Self {
        Point { x: dto.x, y: dto.y }
    }
}

/// Converts one deserialized DTO into a core [`Action`], validating index-aware
/// constraints.
fn convert(index: usize, dto: ActionDto) -> Result<Action> {
    match dto {
        ActionDto::Move { x, y } => Ok(Action::MoveTo(Point { x, y })),
        ActionDto::Click {
            x,
            y,
            button,
            count,
        } => {
            if !(1..=3).contains(&count) {
                return Err(Error::Protocol(format!(
                    "action {index}: click count must be 1..=3"
                )));
            }
            Ok(Action::Click {
                at: Point { x, y },
                button: button.into(),
                count,
            })
        }
        ActionDto::Drag { from, to, button } => Ok(Action::Drag {
            from: from.into(),
            to: to.into(),
            button: button.into(),
        }),
        ActionDto::Scroll { x, y, dx, dy } => Ok(Action::Scroll {
            at: Point { x, y },
            dx,
            dy,
        }),
        ActionDto::Key { key, modifiers } => {
            if key.is_empty() {
                return Err(Error::Protocol(format!(
                    "action {index}: key must not be empty"
                )));
            }
            Ok(Action::Key {
                key,
                modifiers: modifiers.into(),
            })
        }
        ActionDto::Type { text } => Ok(Action::TypeText(text)),
        ActionDto::Wait { ms } => {
            if ms > MAX_WAIT_MS {
                return Err(Error::Protocol(format!(
                    "action {index}: wait must be at most 60000 ms"
                )));
            }
            Ok(Action::Wait(Duration::from_millis(ms)))
        }
    }
}

/// Parses a JSON action batch into typed actions.
///
/// The batch is a JSON array of action objects; unknown fields and invalid
/// values are rejected with [`Error::Protocol`].
pub fn parse_actions(json: &str) -> Result<Vec<Action>> {
    let dtos: Vec<ActionDto> = serde_json::from_str(json)
        .map_err(|e| Error::Protocol(format!("invalid action batch: {e}")))?;
    dtos.into_iter()
        .enumerate()
        .map(|(index, dto)| convert(index, dto))
        .collect()
}

/// Returns the wire name of a trip reason.
pub fn trip_reason_name(reason: TripReason) -> &'static str {
    match reason {
        TripReason::UserInput => "user_input",
        TripReason::Voice => "voice",
        TripReason::HostStop => "host_stop",
        TripReason::GuardLost => "guard_lost",
    }
}

/// Parses a wire-format trip reason name.
pub fn parse_trip_reason(name: &str) -> Result<TripReason> {
    match name {
        "user_input" => Ok(TripReason::UserInput),
        "voice" => Ok(TripReason::Voice),
        "host_stop" => Ok(TripReason::HostStop),
        "guard_lost" => Ok(TripReason::GuardLost),
        other => Err(Error::Protocol(format!("unknown trip reason: {other}"))),
    }
}

/// Serializes a batch execution report to the wire JSON format.
pub fn report_json(report: &BatchReport) -> String {
    let error_text = match &report.outcome {
        BatchOutcome::Failed { error, .. } => error.to_string(),
        _ => String::new(),
    };
    let dto = ReportDto {
        executed: report.executed,
        total: report.total,
        outcome: match &report.outcome {
            BatchOutcome::Completed => "completed",
            BatchOutcome::Tripped(_) => "tripped",
            BatchOutcome::Failed { .. } => "failed",
        },
        reason: match &report.outcome {
            BatchOutcome::Tripped(r) => Some(trip_reason_name(*r)),
            _ => None,
        },
        index: match &report.outcome {
            BatchOutcome::Failed { index, .. } => Some(*index),
            _ => None,
        },
        error: match &report.outcome {
            BatchOutcome::Failed { .. } => Some(error_text.as_str()),
            _ => None,
        },
        note: report.note,
    };
    serde_json::to_string(&dto).unwrap_or_else(|_| {
        String::from("{\"outcome\":\"failed\",\"error\":\"report serialization failed\"}")
    })
}
