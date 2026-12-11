use crate::features::validate_policy::dto::ValidatePolicyCommand;
use crate::features::validate_policy::dto::ValidationResult;
use crate::features::validate_policy::error::ValidatePolicyError;
use async_trait::async_trait;

/// Validation of Cedar policy text, optionally against the configured schema.
#[async_trait]
pub trait ValidatePolicyPort: Send + Sync {
    /// Validate with the implementation's existing schema policy.
    ///
    /// Syntax errors are returned as an invalid result; schema access failures
    /// remain errors rather than successful syntax-only validation.
    async fn validate(
        &self,
        command: ValidatePolicyCommand,
    ) -> Result<ValidationResult, ValidatePolicyError>;

    /// Validate Cedar syntax without consulting a schema or any storage.
    ///
    /// The default preserves existing implementers and shares the same Cedar
    /// parser as schema-aware validation. A valid result describes syntax only:
    /// it grants no permission and makes no schema-compatibility assertion.
    async fn validate_syntax(
        &self,
        command: ValidatePolicyCommand,
    ) -> Result<ValidationResult, ValidatePolicyError> {
        Ok(super::use_case::validate_policy_syntax(&command.content))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ExistingValidator;

    #[async_trait]
    impl ValidatePolicyPort for ExistingValidator {
        async fn validate(
            &self,
            _command: ValidatePolicyCommand,
        ) -> Result<ValidationResult, ValidatePolicyError> {
            Ok(ValidationResult {
                is_valid: false,
                errors: vec!["existing validation".into()],
            })
        }
    }

    #[tokio::test]
    async fn syntax_default_preserves_existing_implementers_and_validate_behavior() {
        let validator: &dyn ValidatePolicyPort = &ExistingValidator;
        let command = || ValidatePolicyCommand {
            content: "permit(principal, action, resource);".into(),
        };
        assert_eq!(
            validator.validate(command()).await.unwrap().errors,
            ["existing validation"]
        );
        assert!(validator.validate_syntax(command()).await.unwrap().is_valid);
        for content in ["", "   ", "permit(principal, action);"] {
            let result = validator
                .validate_syntax(ValidatePolicyCommand {
                    content: content.into(),
                })
                .await
                .unwrap();
            assert!(!result.is_valid);
            assert!(!result.errors.is_empty());
        }
    }
}
