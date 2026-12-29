use serde::{Deserialize, Serialize};

/// Access class information for API responses
#[derive(Debug, Serialize, Clone)]
pub struct AccessClassInfo {
    pub id: String,
    pub display_name: String,
    pub description: String,
    /// Who may reach an app in this class (`None`, `Authenticated`, `Member`),
    /// so clients can order classes and tell when a change widens access.
    pub access_requirement: crate::server::settings::AccessRequirement,
}

/// Response for listing available access classes
#[derive(Debug, Serialize, Clone)]
pub struct ListAccessClassesResponse {
    pub access_classes: Vec<AccessClassInfo>,
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub enum ProjectStatus {
    Running,
    #[default]
    Stopped,
    Deploying,
    Failed,
    Deleting,
    Terminated,
}

impl From<crate::db::models::ProjectStatus> for ProjectStatus {
    fn from(status: crate::db::models::ProjectStatus) -> Self {
        match status {
            crate::db::models::ProjectStatus::Running => ProjectStatus::Running,
            crate::db::models::ProjectStatus::Stopped => ProjectStatus::Stopped,
            crate::db::models::ProjectStatus::Deploying => ProjectStatus::Deploying,
            crate::db::models::ProjectStatus::Failed => ProjectStatus::Failed,
            crate::db::models::ProjectStatus::Deleting => ProjectStatus::Deleting,
            crate::db::models::ProjectStatus::Terminated => ProjectStatus::Terminated,
        }
    }
}

impl From<ProjectStatus> for crate::db::models::ProjectStatus {
    fn from(status: ProjectStatus) -> Self {
        match status {
            ProjectStatus::Running => crate::db::models::ProjectStatus::Running,
            ProjectStatus::Stopped => crate::db::models::ProjectStatus::Stopped,
            ProjectStatus::Deploying => crate::db::models::ProjectStatus::Deploying,
            ProjectStatus::Failed => crate::db::models::ProjectStatus::Failed,
            ProjectStatus::Deleting => crate::db::models::ProjectStatus::Deleting,
            ProjectStatus::Terminated => crate::db::models::ProjectStatus::Terminated,
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(rename_all = "snake_case")]
pub enum ProjectOwner {
    User(String), // User ID
    Team(String), // Team ID
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct Project {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub status: ProjectStatus,
    #[serde(default)]
    pub access_class: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<OwnerInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_deployment_status: Option<String>, // Status of the active deployment
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_deployment_id: Option<String>,
    /// Newest deployment in the production group. Differs from the active one
    /// while a newer deploy is in flight, or after one failed and the active
    /// deployment kept serving.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_deployment_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_deployment_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_url: Option<String>, // Default URL from ingress template
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_url: Option<String>, // Primary URL (starred custom domain, or default URL)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_domain_urls: Vec<String>, // Additional custom domain URLs
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployment_groups: Option<Vec<String>>, // Active deployment groups
    #[serde(default)]
    pub finalizers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub app_users: Vec<UserInfo>, // Users who can access the deployed app
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub app_teams: Vec<TeamInfo>, // Teams whose members can access the deployed app
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>, // URL to where the project code lives (explicitly configured)
    /// Git repository URL resolved from deployment metadata. Populated only when
    /// `source_url` is unset, so the UI can still show where the project is deployed from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_source_url: Option<String>,
    /// Effective deployment defaults (platform defaults, shown to users)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployment_defaults: Option<DeploymentDefaultsInfo>,
    /// Platform-level deployment constraints (min/max ranges)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform_constraints: Option<PlatformConstraintsInfo>,
    /// Quickstart template the project was created from, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template: Option<ProjectTemplateInfo>,
    // Timestamps
    #[serde(default)]
    pub created: String,
    #[serde(default)]
    pub updated: String,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct CreateProjectRequest {
    pub name: String,
    pub access_class: String,
    pub owner: ProjectOwner,
    #[serde(default)]
    pub app_users: Vec<String>, // User emails or IDs
    #[serde(default)]
    pub app_teams: Vec<String>, // Team names or IDs
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>, // URL to where the project code lives
    /// If the project is being created from a quickstart template, the
    /// template id and image:tag at the time of creation are stored on the
    /// project so the UI can surface a "Template" badge and detect when the
    /// catalog has moved ahead of the deployed version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<ProjectTemplateInfo>,
}

/// Template association stored on a project — id of the quickstart entry
/// plus the image:tag that was deployed.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ProjectTemplateInfo {
    pub id: String,
    pub image: String,
}

/// Request body for `PATCH /projects/{name}/template-image` — used by the UI
/// to record the new image:tag after a redeploy triggered by the
/// "Redeploy from template" button.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct UpdateProjectTemplateImageRequest {
    pub image: String,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct CreateProjectResponse {
    pub project: Project,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct UpdateProjectRequest {
    pub name: Option<String>,
    pub access_class: Option<String>,
    pub status: Option<ProjectStatus>,
    pub owner: Option<ProjectOwner>,
    pub app_users: Option<Vec<String>>, // User emails or IDs
    pub app_teams: Option<Vec<String>>, // Team names or IDs
    /// URL to where the project code lives: absent leaves it, `null` clears it.
    #[serde(
        default,
        deserialize_with = "crate::server::environments::models::deserialize_double_option"
    )]
    pub source_url: Option<Option<String>>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct UpdateProjectResponse {
    pub project: Project,
}

// User information for expanded responses
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct UserInfo {
    pub id: String,
    pub email: String,
}

// Team information for expanded responses
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct TeamInfo {
    pub id: String,
    pub name: String,
}

// Owner information enum
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(untagged)]
pub enum OwnerInfo {
    User(UserInfo),
    Team(TeamInfo),
}

/// Effective deployment defaults (from platform settings)
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct DeploymentDefaultsInfo {
    pub replicas: u32,
    pub cpu: String,
    pub memory: String,
}

/// Platform-level deployment constraints (from platform settings)
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct PlatformConstraintsInfo {
    pub min_replicas: u32,
    pub max_replicas: u32,
    pub min_cpu: String,
    pub max_cpu: String,
    pub min_memory: String,
    pub max_memory: String,
}

// Query parameters for project lookup
#[derive(Debug, Deserialize, Clone)]
pub struct GetProjectParams {
    #[serde(default)]
    pub by_id: bool,
}

#[cfg(test)]
mod update_request_tests {
    use super::UpdateProjectRequest;

    #[test]
    fn source_url_distinguishes_absent_null_and_value() {
        let parse = |json: &str| serde_json::from_str::<UpdateProjectRequest>(json).unwrap();
        assert_eq!(parse("{}").source_url, None);
        assert_eq!(parse(r#"{"source_url": null}"#).source_url, Some(None));
        assert_eq!(
            parse(r#"{"source_url": "https://example.com/x"}"#).source_url,
            Some(Some("https://example.com/x".to_string()))
        );
    }
}
