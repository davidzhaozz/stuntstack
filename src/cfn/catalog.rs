//! The resource types that can be deployed, and what is known about their properties.

pub struct Kind {
    pub name: &'static str,
    /// Properties that are passed on.
    known: &'static str,
    /// Properties that are accepted but have no effect here. The README lists them.
    noted: &'static str,
    /// Properties whose change needs a new resource. `*` means all of them.
    fixed: &'static str,
}

const fn k(name: &'static str, known: &'static str, noted: &'static str, fixed: &'static str) -> Kind {
    Kind { name, known, noted, fixed }
}

/// Types that are given an ID and otherwise do nothing: networks, alarms and scaling. The README says so.
const RECORDED: &[(&str, &str)] = &[
    ("AWS::EC2::VPC", "vpc-"), ("AWS::EC2::Subnet", "subnet-"), ("AWS::EC2::SecurityGroup", "sg-"), ("AWS::EC2::SecurityGroupIngress", "sgr-"), ("AWS::EC2::SecurityGroupEgress", "sgr-"),
    ("AWS::EC2::InternetGateway", "igw-"), ("AWS::EC2::VPCGatewayAttachment", "IGW|"), ("AWS::EC2::RouteTable", "rtb-"), ("AWS::EC2::Route", "r-rtb-"), ("AWS::EC2::SubnetRouteTableAssociation", "rtbassoc-"),
    ("AWS::EC2::EIP", "eipalloc-"), ("AWS::EC2::NatGateway", "nat-"), ("AWS::EC2::VPCEndpoint", "vpce-"), ("AWS::EC2::FlowLog", "fl-"), ("AWS::EC2::VPCCidrBlock", "vpc-cidr-assoc-"), ("AWS::EC2::EgressOnlyInternetGateway", "eigw-"),
    ("AWS::EC2::NetworkAcl", "acl-"), ("AWS::EC2::NetworkAclEntry", "acle-"), ("AWS::EC2::SubnetNetworkAclAssociation", "aclassoc-"),
    ("AWS::CloudWatch::Alarm", ""), ("AWS::CloudWatch::CompositeAlarm", ""), ("AWS::CloudWatch::Dashboard", ""), ("AWS::Logs::MetricFilter", ""),
    ("AWS::ApplicationAutoScaling::ScalableTarget", ""), ("AWS::ApplicationAutoScaling::ScalingPolicy", ""), ("AWS::CDK::Metadata", ""),
];

const KINDS: &[Kind] = &[
    k("AWS::ApiGateway::Account", "CloudWatchRoleArn", "", ""),
    k("AWS::ApiGateway::ApiKey", "Name Description Enabled Value Tags", "GenerateDistinctId StageKeys CustomerId", "Name Value"),
    k("AWS::ApiGateway::Authorizer", "RestApiId Name Type AuthorizerUri IdentitySource IdentityValidationExpression AuthorizerResultTtlInSeconds", "AuthType AuthorizerCredentials", "*"),
    k("AWS::ApiGateway::Deployment", "RestApiId Description StageName", "", "*"),
    k("AWS::ApiGateway::GatewayResponse", "RestApiId ResponseType StatusCode ResponseParameters ResponseTemplates", "", "RestApiId ResponseType"),
    k("AWS::ApiGateway::Method", "RestApiId ResourceId HttpMethod AuthorizationType AuthorizerId ApiKeyRequired RequestParameters RequestModels RequestValidatorId MethodResponses Integration", "OperationName AuthorizationScopes", "RestApiId ResourceId HttpMethod"),
    k("AWS::ApiGateway::Model", "RestApiId Name Description ContentType Schema", "", "*"),
    k("AWS::ApiGateway::RequestValidator", "RestApiId Name ValidateRequestBody ValidateRequestParameters", "", "*"),
    k("AWS::ApiGateway::Resource", "RestApiId ParentId PathPart", "", "*"),
    k("AWS::ApiGateway::RestApi", "Name Description BinaryMediaTypes ApiKeySourceType EndpointConfiguration MinimumCompressionSize DisableExecuteApiEndpoint Tags", "Policy SecurityPolicy EndpointAccessMode", ""),
    k("AWS::ApiGateway::Stage", "RestApiId StageName DeploymentId Description Variables TracingEnabled Tags", "MethodSettings AccessLogSetting CacheClusterEnabled CacheClusterSize", "RestApiId StageName"),
    k("AWS::ApiGateway::UsagePlan", "UsagePlanName Description ApiStages Quota Throttle Tags", "", "*"),
    k("AWS::ApiGateway::UsagePlanKey", "KeyId KeyType UsagePlanId", "", "*"),
    k("AWS::ApiGatewayV2::Api", "Name ProtocolType RouteSelectionExpression CorsConfiguration Description Target RouteKey DisableExecuteApiEndpoint Version ApiKeySelectionExpression Tags", "IpAddressType CredentialsArn FailOnWarnings", "ProtocolType Target RouteKey"),
    k("AWS::ApiGatewayV2::Authorizer", "ApiId Name AuthorizerType AuthorizerUri IdentitySource JwtConfiguration AuthorizerPayloadFormatVersion EnableSimpleResponses AuthorizerResultTtlInSeconds IdentityValidationExpression", "AuthorizerCredentialsArn", "ApiId AuthorizerType"),
    k("AWS::ApiGatewayV2::Deployment", "ApiId Description StageName", "", "*"),
    k("AWS::ApiGatewayV2::Integration", "ApiId IntegrationType IntegrationUri IntegrationMethod IntegrationSubtype PayloadFormatVersion RequestParameters RequestTemplates TemplateSelectionExpression TimeoutInMillis Description ConnectionType PassthroughBehavior ContentHandlingStrategy", "CredentialsArn", "ApiId IntegrationSubtype"),
    k("AWS::ApiGatewayV2::Route", "ApiId RouteKey Target AuthorizationType AuthorizerId AuthorizationScopes ApiKeyRequired OperationName ModelSelectionExpression RequestModels RequestParameters RouteResponseSelectionExpression", "", "ApiId"),
    k("AWS::ApiGatewayV2::RouteResponse", "ApiId RouteId RouteResponseKey ModelSelectionExpression ResponseModels ResponseParameters", "", "*"),
    k("AWS::ApiGatewayV2::Stage", "ApiId StageName AutoDeploy DeploymentId Description StageVariables DefaultRouteSettings RouteSettings Tags", "AccessLogSettings AccessPolicyId ClientCertificateId", "ApiId StageName"),
    k("AWS::CloudFormation::CustomResource", "", "", "ServiceToken"),
    k("AWS::CloudFormation::Stack", "TemplateURL Parameters Tags", "NotificationARNs TimeoutInMinutes", ""),
    k("AWS::DynamoDB::GlobalTable", "TableName KeySchema AttributeDefinitions BillingMode GlobalSecondaryIndexes LocalSecondaryIndexes StreamSpecification SSESpecification TimeToLiveSpecification Replicas", "WriteProvisionedThroughputSettings WriteOnDemandThroughputSettings WarmThroughput MultiRegionConsistency", "TableName KeySchema LocalSecondaryIndexes"),
    k("AWS::DynamoDB::Table", "TableName KeySchema AttributeDefinitions BillingMode ProvisionedThroughput GlobalSecondaryIndexes LocalSecondaryIndexes StreamSpecification SSESpecification TimeToLiveSpecification DeletionProtectionEnabled TableClass Tags", "PointInTimeRecoverySpecification ContributorInsightsSpecification OnDemandThroughput WarmThroughput ResourcePolicy", "TableName KeySchema LocalSecondaryIndexes"),
    k("AWS::ECR::Repository", "RepositoryName ImageTagMutability ImageScanningConfiguration EncryptionConfiguration LifecyclePolicy RepositoryPolicyText EmptyOnDelete Tags", "", "RepositoryName EncryptionConfiguration"),
    k("AWS::ECS::Cluster", "ClusterName ClusterSettings Configuration CapacityProviders DefaultCapacityProviderStrategy Tags", "", "ClusterName"),
    k("AWS::ECS::Service", "ServiceName Cluster TaskDefinition DesiredCount LaunchType LoadBalancers NetworkConfiguration DeploymentConfiguration HealthCheckGracePeriodSeconds PlatformVersion PropagateTags EnableECSManagedTags SchedulingStrategy CapacityProviderStrategy ServiceRegistries DeploymentController ServiceConnectConfiguration VolumeConfigurations Tags", "Role EnableExecuteCommand PlacementConstraints PlacementStrategies AvailabilityZoneRebalancing", "ServiceName Cluster LaunchType SchedulingStrategy"),
    k("AWS::ECS::TaskDefinition", "Family ContainerDefinitions Cpu Memory NetworkMode ExecutionRoleArn TaskRoleArn RequiresCompatibilities RuntimePlatform Volumes EphemeralStorage PidMode IpcMode PlacementConstraints ProxyConfiguration InferenceAccelerators Tags", "EnableFaultInjection", "*"),
    k("AWS::ElasticLoadBalancingV2::Listener", "LoadBalancerArn Port Protocol DefaultActions Certificates SslPolicy MutualAuthentication", "AlpnPolicy ListenerAttributes", "LoadBalancerArn"),
    k("AWS::ElasticLoadBalancingV2::ListenerRule", "ListenerArn Priority Conditions Actions", "", "ListenerArn"),
    k("AWS::ElasticLoadBalancingV2::LoadBalancer", "Name Type Scheme Subnets SubnetMappings SecurityGroups IpAddressType LoadBalancerAttributes Tags", "", "Name Type Scheme"),
    k("AWS::ElasticLoadBalancingV2::TargetGroup", "Name Port Protocol ProtocolVersion TargetType VpcId Targets TargetGroupAttributes HealthCheckEnabled HealthCheckIntervalSeconds HealthCheckPath HealthCheckPort HealthCheckProtocol HealthCheckTimeoutSeconds HealthyThresholdCount UnhealthyThresholdCount Matcher Tags", "IpAddressType", "Name Port Protocol ProtocolVersion TargetType VpcId"),
    k("AWS::Events::Archive", "ArchiveName SourceArn Description EventPattern RetentionDays", "KmsKeyIdentifier", "ArchiveName SourceArn"),
    k("AWS::Events::EventBus", "Name Description Tags", "Policy KmsKeyIdentifier DeadLetterConfig LogConfig", "Name"),
    k("AWS::Events::EventBusPolicy", "", "EventBusName StatementId Statement Action Principal Condition", ""),
    k("AWS::Events::Rule", "Name EventBusName Description EventPattern ScheduleExpression State RoleArn Targets Tags", "", "Name EventBusName"),
    k("AWS::IAM::AccessKey", "UserName Status", "Serial", "UserName Serial"),
    k("AWS::IAM::Group", "GroupName Path ManagedPolicyArns Policies", "", "GroupName Path"),
    k("AWS::IAM::InstanceProfile", "InstanceProfileName Path Roles", "", "InstanceProfileName Path"),
    k("AWS::IAM::ManagedPolicy", "ManagedPolicyName Path Description PolicyDocument Roles Users Groups", "", "ManagedPolicyName Path Description"),
    k("AWS::IAM::Policy", "PolicyName PolicyDocument Roles Users Groups", "", "PolicyName"),
    k("AWS::IAM::Role", "RoleName Path AssumeRolePolicyDocument Description ManagedPolicyArns Policies MaxSessionDuration PermissionsBoundary Tags", "", "RoleName Path"),
    k("AWS::IAM::RolePolicy", "RoleName PolicyName PolicyDocument", "", "RoleName PolicyName"),
    k("AWS::IAM::User", "UserName Path Groups ManagedPolicyArns Policies PermissionsBoundary Tags", "LoginProfile", "UserName Path"),
    k("AWS::IAM::UserToGroupAddition", "GroupName Users", "", "*"),
    k("AWS::KMS::Alias", "AliasName TargetKeyId", "", "AliasName"),
    k("AWS::KMS::Key", "Description KeyPolicy KeySpec KeyUsage Enabled EnableKeyRotation RotationPeriodInDays PendingWindowInDays MultiRegion Origin Tags", "BypassPolicyLockoutSafetyCheck", "KeySpec KeyUsage MultiRegion Origin"),
    k("AWS::Lambda::Alias", "FunctionName Name FunctionVersion Description RoutingConfig", "ProvisionedConcurrencyConfig", "FunctionName Name"),
    k("AWS::Lambda::EventInvokeConfig", "FunctionName Qualifier MaximumRetryAttempts MaximumEventAgeInSeconds DestinationConfig", "", "FunctionName Qualifier"),
    k("AWS::Lambda::EventSourceMapping", "EventSourceArn FunctionName BatchSize Enabled MaximumBatchingWindowInSeconds StartingPosition FunctionResponseTypes FilterCriteria MaximumRetryAttempts MaximumRecordAgeInSeconds ParallelizationFactor BisectBatchOnFunctionError DestinationConfig ScalingConfig TumblingWindowInSeconds Topics Queues SourceAccessConfigurations SelfManagedEventSource KmsKeyArn Tags", "MetricsConfig LoggingConfig", "EventSourceArn StartingPosition"),
    k("AWS::Lambda::Function", "FunctionName Code Role Handler Runtime Description Timeout MemorySize Environment Layers Architectures PackageType ImageConfig ReservedConcurrentExecutions TracingConfig DeadLetterConfig EphemeralStorage LoggingConfig KmsKeyArn VpcConfig FileSystemConfigs SnapStart CapacityProviderConfig DurableConfig TenancyConfig CodeSigningConfigArn Tags", "RuntimeManagementConfig RecursiveLoop", "FunctionName PackageType"),
    k("AWS::Lambda::LayerVersion", "LayerName Description Content CompatibleRuntimes CompatibleArchitectures LicenseInfo", "", "*"),
    k("AWS::Lambda::LayerVersionPermission", "", "LayerVersionArn Action Principal OrganizationId", ""),
    k("AWS::Lambda::Permission", "FunctionName Action Principal SourceArn SourceAccount FunctionUrlAuthType", "EventSourceToken PrincipalOrgID InvokedViaFunctionUrl", "*"),
    k("AWS::Lambda::Url", "TargetFunctionArn Qualifier AuthType Cors InvokeMode", "", "TargetFunctionArn Qualifier"),
    k("AWS::Lambda::Version", "FunctionName Description CodeSha256", "ProvisionedConcurrencyConfig RuntimePolicy", "*"),
    k("AWS::Logs::LogGroup", "LogGroupName RetentionInDays Tags", "KmsKeyId LogGroupClass FieldIndexPolicies ResourcePolicyDocument DeletionProtectionEnabled", "LogGroupName"),
    k("AWS::Logs::LogStream", "LogGroupName LogStreamName", "", "*"),
    k("AWS::Logs::ResourcePolicy", "", "PolicyName PolicyDocument", "PolicyName"),
    k("AWS::S3::Bucket", "BucketName VersioningConfiguration BucketEncryption CorsConfiguration LifecycleConfiguration PublicAccessBlockConfiguration OwnershipControls NotificationConfiguration Tags", "AccessControl LoggingConfiguration MetricsConfigurations IntelligentTieringConfigurations AnalyticsConfigurations InventoryConfigurations AccelerateConfiguration", "BucketName"),
    k("AWS::S3::BucketPolicy", "Bucket PolicyDocument", "", "Bucket"),
    k("AWS::SNS::Subscription", "TopicArn Protocol Endpoint FilterPolicy FilterPolicyScope RawMessageDelivery RedrivePolicy DeliveryPolicy SubscriptionRoleArn", "Region", "TopicArn Protocol Endpoint"),
    k("AWS::SNS::Topic", "TopicName DisplayName FifoTopic ContentBasedDeduplication KmsMasterKeyId Subscription SignatureVersion TracingConfig FifoThroughputScope Tags", "DataProtectionPolicy DeliveryStatusLogging ArchivePolicy", "TopicName FifoTopic"),
    k("AWS::SNS::TopicPolicy", "Topics PolicyDocument", "", ""),
    k("AWS::SQS::Queue", "QueueName FifoQueue ContentBasedDeduplication DeduplicationScope FifoThroughputLimit DelaySeconds MaximumMessageSize MessageRetentionPeriod ReceiveMessageWaitTimeSeconds VisibilityTimeout RedrivePolicy RedriveAllowPolicy KmsMasterKeyId KmsDataKeyReusePeriodSeconds SqsManagedSseEnabled Tags", "", "QueueName FifoQueue"),
    k("AWS::SQS::QueuePolicy", "Queues PolicyDocument", "", ""),
    k("AWS::SSM::Parameter", "Name Type Value Description AllowedPattern Tier DataType Policies Tags", "", "Name"),
    k("AWS::SecretsManager::ResourcePolicy", "SecretId ResourcePolicy", "BlockPublicPolicy", "SecretId"),
    k("AWS::SecretsManager::RotationSchedule", "SecretId RotationLambdaARN RotationRules RotateImmediatelyOnUpdate", "", "SecretId"),
    k("AWS::SecretsManager::Secret", "Name Description SecretString GenerateSecretString KmsKeyId Tags", "", "Name"),
    k("AWS::StepFunctions::Activity", "Name Tags", "", "Name"),
    k("AWS::StepFunctions::StateMachine", "StateMachineName StateMachineType RoleArn Definition DefinitionString DefinitionS3Location DefinitionSubstitutions LoggingConfiguration TracingConfiguration EncryptionConfiguration Tags", "", "StateMachineName StateMachineType"),
];

pub fn is_custom(kind: &str) -> bool {
    kind.starts_with("Custom::") || kind == "AWS::CloudFormation::CustomResource"
}
/// How IDs start, for types that are only recorded.
pub fn recorded(kind: &str) -> Option<&'static str> {
    RECORDED.iter().find(|r| r.0 == kind).map(|r| r.1)
}
pub fn find(kind: &str) -> Option<&'static Kind> {
    let kind = if is_custom(kind) { "AWS::CloudFormation::CustomResource" } else { kind };
    KINDS.iter().find(|k| k.name == kind)
}
pub fn exists(kind: &str) -> bool {
    find(kind).is_some() || recorded(kind).is_some()
}

impl Kind {
    fn has(list: &str, p: &str) -> bool {
        list.split(' ').any(|x| x == p)
    }
    /// Properties that would be ignored without anyone knowing.
    pub fn unknown(&self, p: &str) -> bool {
        self.name != "AWS::CloudFormation::CustomResource" && !Self::has(self.known, p) && !Self::has(self.noted, p)
    }
    pub fn needs_new(&self, p: &str) -> bool {
        self.fixed == "*" || Self::has(self.fixed, p)
    }
    pub fn takes_tags(&self) -> bool {
        Self::has(self.known, "Tags") && self.name != "AWS::CloudFormation::Stack"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lists_are_in_order_and_agree() {
        assert!(KINDS.windows(2).all(|w| w[0].name < w[1].name));
        for k in KINDS {
            assert!(k.fixed.split(' ').all(|p| p.is_empty() || p == "*" || !k.unknown(p)), "{}", k.name);
            assert!(recorded(k.name).is_none());
        }
        assert!(find("Custom::Thing").is_some() && find("AWS::X::Y").is_none());
    }
}
