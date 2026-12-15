// SPDX-FileCopyrightText: 2023 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::api::Json;
use crate::api::{handle_error, AppState, CCError};
use crate::setting::{
    Function, FunctionUID, STABILIZATION_WINDOW_DOWN_SECONDS_MAX,
    STABILIZATION_WINDOW_UP_SECONDS_MAX,
};
use axum::extract::{Path, State};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::validate_name_string;

pub async fn get_all(
    State(AppState {
        function_handle, ..
    }): State<AppState>,
) -> Result<Json<FunctionsDto>, CCError> {
    function_handle
        .get_all()
        .await
        .map(|functions| Json(FunctionsDto { functions }))
        .map_err(handle_error)
}

pub async fn save_order(
    State(AppState {
        function_handle, ..
    }): State<AppState>,
    Json(functions_dto): Json<FunctionsDto>,
) -> Result<(), CCError> {
    function_handle
        .save_order(functions_dto.functions)
        .await
        .map_err(handle_error)
}

pub async fn create(
    State(AppState {
        function_handle, ..
    }): State<AppState>,
    Json(function): Json<Function>,
) -> Result<(), CCError> {
    validate_function(&function)?;
    function_handle.create(function).await.map_err(handle_error)
}

pub async fn update(
    State(AppState {
        function_handle, ..
    }): State<AppState>,
    Json(function): Json<Function>,
) -> Result<(), CCError> {
    validate_function(&function)?;
    function_handle.update(function).await.map_err(handle_error)
}

pub async fn delete(
    Path(path): Path<FunctionPath>,
    State(AppState {
        function_handle, ..
    }): State<AppState>,
) -> Result<(), CCError> {
    function_handle
        .delete(path.function_uid)
        .await
        .map_err(handle_error)
}

pub fn validate_function(function: &Function) -> Result<(), CCError> {
    validate_name_string(&function.name)?;
    if function.uid.is_empty() {
        return Err(CCError::UserError {
            msg: "Invalid Function UID, cannot be empty".to_string(),
        });
    }
    let mut invalid_msg: Option<String> = None;
    if function.step_size_min < 1 {
        invalid_msg = Some("duty_minimum must be greater than 0".to_string());
    } else if function.step_size_min > 100 {
        invalid_msg = Some("duty_minimum must be less than 101".to_string());
    } else if function.step_size_max > 100 {
        invalid_msg = Some("duty_maximum must be less than 101".to_string());
    } else if function.step_size_min > function.step_size_max && function.step_size_max != 0 {
        invalid_msg = Some(
            "duty_minimum must be at most duty_maximum when using a non-fixed step size"
                .to_string(),
        );
    } else if function.step_size_min_decreasing > 100 {
        invalid_msg = Some("step_size_min_decreasing must be less than 101".to_string());
    } else if function.step_size_max_decreasing > 100 {
        invalid_msg = Some("step_size_max_decreasing must be less than 101".to_string());
    } else if function.step_size_min_decreasing > function.step_size_max_decreasing
        && function.step_size_max_decreasing != 0
    {
        invalid_msg = Some(
            "step_size_min_decreasing must be at most step_size_max_decreasing \
            when using a non-fixed step size"
                .to_string(),
        );
    } else if function.stabilization_window_up() > STABILIZATION_WINDOW_UP_SECONDS_MAX {
        invalid_msg = Some(format!(
            "stabilization_window_up must be at most {STABILIZATION_WINDOW_UP_SECONDS_MAX}"
        ));
    } else if function.stabilization_window_down() > STABILIZATION_WINDOW_DOWN_SECONDS_MAX {
        invalid_msg = Some(format!(
            "stabilization_window_down must be at most {STABILIZATION_WINDOW_DOWN_SECONDS_MAX}"
        ));
    } else if function.has_stabilization_window() {
        if function.has_hysteresis() {
            invalid_msg = Some(
                "stabilization windows cannot be combined with hysteresis: deviance and \
                response_delay must be 0 and only_downward false"
                    .to_string(),
            );
        }
    }
    if let Some(msg) = invalid_msg {
        Err(CCError::UserError { msg })
    } else {
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FunctionsDto {
    functions: Vec<Function>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FunctionPath {
    function_uid: FunctionUID,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setting::FunctionKind;

    fn valid_function() -> Function {
        Function {
            uid: "test-uid".to_string(),
            name: "Test Function".to_string(),
            step_size_min: 2,
            step_size_max: 100,
            step_size_min_decreasing: 0,
            step_size_max_decreasing: 0,
            threshold_hopping: true,
            bypass_min_at_extremes: false,
            kind: FunctionKind::Standard {
                deviance: None,
                only_downward: None,
                response_delay: None,
                stabilization_window_up: 0,
                stabilization_window_down: 0,
            },
        }
    }

    #[test]
    fn test_validate_function_valid() {
        let func = valid_function();
        assert!(validate_function(&func).is_ok());
    }

    #[test]
    fn test_validate_function_valid_fixed_step() {
        let mut func = valid_function();
        func.step_size_min = 5;
        func.step_size_max = 0;
        assert!(validate_function(&func).is_ok());
    }

    #[test]
    fn test_validate_function_step_size_min_zero() {
        let mut func = valid_function();
        func.step_size_min = 0;
        let Err(CCError::UserError { msg }) = validate_function(&func) else {
            panic!("expected a user error");
        };
        let wire = serde_json::to_value(&func).unwrap();
        assert!(wire.get("duty_minimum").is_some());
        assert!(msg.starts_with("duty_minimum "), "{msg}");
    }

    #[test]
    fn test_validate_function_step_size_min_over_100() {
        let mut func = valid_function();
        func.step_size_min = 101;
        assert!(validate_function(&func).is_err());
    }

    #[test]
    fn test_validate_function_step_size_max_over_100() {
        let mut func = valid_function();
        func.step_size_max = 101;
        assert!(validate_function(&func).is_err());
    }

    #[test]
    fn test_validate_function_min_greater_than_max() {
        let mut func = valid_function();
        func.step_size_min = 50;
        func.step_size_max = 25;
        assert!(validate_function(&func).is_err());
    }

    #[test]
    fn test_validate_function_decreasing_min_over_100() {
        let mut func = valid_function();
        func.step_size_min_decreasing = 101;
        assert!(validate_function(&func).is_err());
    }

    #[test]
    fn test_validate_function_decreasing_max_over_100() {
        let mut func = valid_function();
        func.step_size_max_decreasing = 101;
        assert!(validate_function(&func).is_err());
    }

    #[test]
    fn test_validate_function_decreasing_min_greater_than_max() {
        let mut func = valid_function();
        func.step_size_min_decreasing = 50;
        func.step_size_max_decreasing = 25;
        assert!(validate_function(&func).is_err());
    }

    #[test]
    fn a_duty_minimum_above_duty_maximum_names_the_bound() {
        let mut func = valid_function();
        func.step_size_min = 10;
        func.step_size_max = 5;
        let Err(CCError::UserError { msg }) = validate_function(&func) else {
            panic!("expected a user error");
        };
        assert!(
            msg.contains("duty_minimum must be at most duty_maximum"),
            "{msg}"
        );
    }

    #[test]
    fn a_decreasing_minimum_above_its_maximum_names_the_bound() {
        let mut func = valid_function();
        func.step_size_min_decreasing = 10;
        func.step_size_max_decreasing = 5;
        let Err(CCError::UserError { msg }) = validate_function(&func) else {
            panic!("expected a user error");
        };
        assert!(
            msg.contains("step_size_min_decreasing must be at most step_size_max_decreasing"),
            "{msg}"
        );
    }

    #[test]
    fn equal_minimum_and_maximum_step_sizes_are_valid() {
        let mut func = valid_function();
        func.step_size_min = 10;
        func.step_size_max = 10;
        func.step_size_min_decreasing = 10;
        func.step_size_max_decreasing = 10;
        assert!(validate_function(&func).is_ok());
    }

    #[test]
    fn test_validate_function_decreasing_fixed_step() {
        let mut func = valid_function();
        func.step_size_min_decreasing = 10;
        func.step_size_max_decreasing = 0;
        assert!(validate_function(&func).is_ok());
    }

    #[test]
    fn test_validate_function_empty_name() {
        let mut func = valid_function();
        func.name = String::new();
        assert!(validate_function(&func).is_err());
    }

    #[test]
    fn test_validate_function_boundary_values() {
        let mut func = valid_function();
        func.step_size_min = 1;
        func.step_size_max = 100;
        assert!(validate_function(&func).is_ok());

        func.step_size_min = 100;
        func.step_size_max = 100;
        assert!(validate_function(&func).is_ok());
    }

    fn windowed_function(
        deviance: f64,
        only_downward: bool,
        response_delay: u8,
        stabilization_window_up: u8,
        stabilization_window_down: u16,
    ) -> Function {
        Function {
            kind: FunctionKind::Standard {
                deviance: Some(deviance),
                only_downward: Some(only_downward),
                response_delay: Some(response_delay),
                stabilization_window_up,
                stabilization_window_down,
            },
            ..valid_function()
        }
    }

    fn user_error_msg(function: &Function) -> String {
        let Err(CCError::UserError { msg }) = validate_function(function) else {
            panic!("expected a user error");
        };
        msg
    }

    #[test]
    fn stabilization_windows_at_their_maximums_are_valid() {
        let function = windowed_function(0.0, false, 0, 30, 300);
        assert!(validate_function(&function).is_ok());
    }

    #[test]
    fn stabilization_windows_beyond_their_maximums_are_rejected() {
        let msg = user_error_msg(&windowed_function(0.0, false, 0, 31, 0));
        assert!(msg.starts_with("stabilization_window_up "), "{msg}");
        let msg = user_error_msg(&windowed_function(0.0, false, 0, 0, 301));
        assert!(msg.starts_with("stabilization_window_down "), "{msg}");
    }

    #[test]
    fn a_stabilization_window_with_any_hysteresis_is_rejected() {
        for function in [
            windowed_function(0.5, false, 0, 3, 0),
            windowed_function(0.0, true, 0, 0, 60),
            windowed_function(0.0, false, 1, 3, 60),
        ] {
            let msg = user_error_msg(&function);
            assert!(msg.contains("cannot be combined with hysteresis"), "{msg}");
        }
    }

    #[test]
    fn hysteresis_without_a_window_is_valid() {
        let function = windowed_function(2.0, true, 5, 0, 0);
        assert!(validate_function(&function).is_ok());
    }

    #[test]
    fn an_empty_uid_is_rejected() {
        let function = Function {
            uid: String::new(),
            ..valid_function()
        };
        assert!(matches!(
            validate_function(&function),
            Err(CCError::UserError { .. })
        ));
    }
}
