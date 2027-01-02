//! Resource description of the emitting service.

use std::fmt;

use crate::attributes::{AttributeLimits, Attributes, Key, Value};
use crate::error::TelemetryError;

/// Semantic key of the service name.
const SERVICE_NAME: &str = "service.name";
/// Semantic key of the service version.
const SERVICE_VERSION: &str = "service.version";
/// Semantic key of the service instance id.
const SERVICE_INSTANCE_ID: &str = "service.instance.id";
/// Semantic key of the deployment environment.
const DEPLOYMENT_ENVIRONMENT: &str = "deployment.environment.name";

/// Keys owned by the builder methods; an `extra` attribute may not use them.
const SEMANTIC_KEYS: [&str; 4] = [
    SERVICE_NAME,
    SERVICE_VERSION,
    SERVICE_INSTANCE_ID,
    DEPLOYMENT_ENVIRONMENT,
];

/// The description of the service that emits telemetry.
///
/// A resource holds the semantic attributes (`service.name`, `service.version`,
/// `service.instance.id`, `deployment.environment.name`) merged with caller extras, sorted by key
/// and within [`AttributeLimits`]. It reads no environment variable; the `OTEL_*` tier belongs to
/// configuration. `Debug` prints keys and value kinds only, never values.
///
/// # Examples
///
/// ```
/// use pawells_metrics::Resource;
///
/// let resource = Resource::builder("checkout")
///     .service_version("1.4.2")
///     .deployment_environment("prod")
///     .build()?;
/// assert_eq!(resource.service_name(), "checkout");
/// assert_eq!(resource.attributes().len(), 3);
/// # Ok::<(), pawells_metrics::TelemetryError>(())
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct Resource {
    service_name: String,
    attributes: Attributes,
}

impl Resource {
    /// Starts a builder for a service called `service_name`.
    pub fn builder(service_name: impl Into<String>) -> ResourceBuilder {
        ResourceBuilder {
            service_name: service_name.into(),
            service_version: None,
            service_instance_id: None,
            deployment_environment: None,
            extra: Vec::new(),
            limits: AttributeLimits::default(),
        }
    }

    /// The service name as stored, after the value limits were applied.
    #[must_use]
    pub fn service_name(&self) -> &str {
        &self.service_name
    }

    /// The semantic attributes merged with the extras, in key order.
    #[must_use]
    pub fn attributes(&self) -> &Attributes {
        &self.attributes
    }
}

impl fmt::Debug for Resource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Resource")
            .field("attributes", &self.attributes)
            .finish()
    }
}

/// Builder for a [`Resource`], created by [`Resource::builder`].
///
/// `Debug` prints which parts are set, never their content.
#[derive(Clone)]
#[must_use]
pub struct ResourceBuilder {
    service_name: String,
    service_version: Option<String>,
    service_instance_id: Option<String>,
    deployment_environment: Option<String>,
    extra: Vec<(Key, Value)>,
    limits: AttributeLimits,
}

impl ResourceBuilder {
    /// Sets `service.version`.
    pub fn service_version(mut self, version: impl Into<String>) -> Self {
        self.service_version = Some(version.into());
        self
    }

    /// Sets `service.instance.id`.
    pub fn service_instance_id(mut self, id: impl Into<String>) -> Self {
        self.service_instance_id = Some(id.into());
        self
    }

    /// Sets `deployment.environment.name`.
    pub fn deployment_environment(mut self, environment: impl Into<String>) -> Self {
        self.deployment_environment = Some(environment.into());
        self
    }

    /// Adds extra attributes; a repeated key keeps the last value.
    ///
    /// A key equal to a semantic key makes [`build`](Self::build) fail.
    pub fn extra(mut self, attributes: Attributes) -> Self {
        self.extra
            .extend(attributes.iter().map(|(k, v)| (k.clone(), v.clone())));
        self
    }

    /// Replaces the default [`AttributeLimits`] applied at build time.
    pub fn limits(mut self, limits: AttributeLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Builds the resource.
    ///
    /// # Errors
    ///
    /// - [`TelemetryError::InvalidName`] when the service name is empty.
    /// - [`TelemetryError::InvalidLabel`] when an extra attribute uses a semantic key
    ///   (`service.name`, `service.version`, `service.instance.id`,
    ///   `deployment.environment.name`); it is never silently overridden.
    ///
    /// The errors do not carry the offending text.
    ///
    /// # Examples
    ///
    /// ```
    /// use pawells_metrics::{Attributes, Key, Resource, TelemetryError, Value};
    ///
    /// assert_eq!(Resource::builder("").build(), Err(TelemetryError::InvalidName));
    ///
    /// let clash = Attributes::from_pairs([(Key::new("service.name")?, Value::from("other"))]);
    /// assert_eq!(
    ///     Resource::builder("svc").extra(clash).build(),
    ///     Err(TelemetryError::InvalidLabel),
    /// );
    /// # Ok::<(), pawells_metrics::TelemetryError>(())
    /// ```
    pub fn build(self) -> Result<Resource, TelemetryError> {
        if self.service_name.is_empty() {
            return Err(TelemetryError::InvalidName);
        }
        if self
            .extra
            .iter()
            .any(|(k, _)| SEMANTIC_KEYS.contains(&k.as_str()))
        {
            return Err(TelemetryError::InvalidLabel);
        }
        let mut pairs = Vec::with_capacity(self.extra.len().saturating_add(SEMANTIC_KEYS.len()));
        pairs.push((Key::new(SERVICE_NAME)?, Value::Str(self.service_name)));
        let optional = [
            (SERVICE_VERSION, self.service_version),
            (SERVICE_INSTANCE_ID, self.service_instance_id),
            (DEPLOYMENT_ENVIRONMENT, self.deployment_environment),
        ];
        for (name, value) in optional {
            if let Some(value) = value {
                pairs.push((Key::new(name)?, Value::Str(value)));
            }
        }
        pairs.extend(self.extra);
        let (attributes, _report) = Attributes::normalize(pairs, &self.limits);
        let service_name = match attributes.get(SERVICE_NAME) {
            Some(Value::Str(name)) => name.clone(),
            _ => return Err(TelemetryError::LimitExceeded),
        };
        Ok(Resource {
            service_name,
            attributes,
        })
    }
}

impl fmt::Debug for ResourceBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResourceBuilder")
            .field("service_version", &self.service_version.is_some())
            .field("service_instance_id", &self.service_instance_id.is_some())
            .field(
                "deployment_environment",
                &self.deployment_environment.is_some(),
            )
            .field("extra", &self.extra.len())
            .finish_non_exhaustive()
    }
}
