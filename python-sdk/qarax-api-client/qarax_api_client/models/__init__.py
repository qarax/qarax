"""Contains all the data models used in inputs/outputs"""

from .accelerator_config import AcceleratorConfig
from .attach_disk_request import AttachDiskRequest
from .attach_host_request import AttachHostRequest
from .attach_pool_host_request import AttachPoolHostRequest
from .attach_security_group_request import AttachSecurityGroupRequest
from .audit_action import AuditAction
from .audit_log import AuditLog
from .audit_log_page import AuditLogPage
from .audit_resource_type import AuditResourceType
from .backup import Backup
from .backup_page import BackupPage
from .backup_status import BackupStatus
from .backup_type import BackupType
from .boot_mode import BootMode
from .boot_source import BootSource
from .boot_source_page import BootSourcePage
from .commit_vm_request import CommitVmRequest
from .commit_vm_response import CommitVmResponse
from .configure_sandbox_pool_request import ConfigureSandboxPoolRequest
from .copy_backup_request import CopyBackupRequest
from .copy_backup_response import CopyBackupResponse
from .create_backup_request import CreateBackupRequest
from .create_disk_request import CreateDiskRequest
from .create_disk_response import CreateDiskResponse
from .create_sandbox_response import CreateSandboxResponse
from .create_snapshot_request import CreateSnapshotRequest
from .create_vm_response import CreateVmResponse
from .create_vm_template_from_vm_request import CreateVmTemplateFromVmRequest
from .deploy_host_request import DeployHostRequest
from .disk_resize_request import DiskResizeRequest
from .exec_request import ExecRequest
from .exec_request_env import ExecRequestEnv
from .file_info import FileInfo
from .file_kind import FileKind
from .fork_sandbox_request import ForkSandboxRequest
from .hook_execution import HookExecution
from .hook_execution_page import HookExecutionPage
from .hook_execution_status import HookExecutionStatus
from .hook_scope import HookScope
from .host import Host
from .host_evacuate_response import HostEvacuateResponse
from .host_gpu import HostGpu
from .host_numa_node import HostNumaNode
from .host_page import HostPage
from .host_placement_labels import HostPlacementLabels
from .host_resource_capacity import HostResourceCapacity
from .host_status import HostStatus
from .hypervisor import Hypervisor
from .image_boot import ImageBoot
from .import_to_pool_request import ImportToPoolRequest
from .import_to_pool_response import ImportToPoolResponse
from .instance_type import InstanceType
from .instance_type_page import InstanceTypePage
from .interface_type import InterfaceType
from .ip_allocation import IpAllocation
from .job import Job
from .job_status import JobStatus
from .job_type import JobType
from .lifecycle_hook import LifecycleHook
from .lifecycle_hook_page import LifecycleHookPage
from .migration_memory_mode import MigrationMemoryMode
from .migration_options import MigrationOptions
from .migration_timeout_action import MigrationTimeoutAction
from .network import Network
from .network_host import NetworkHost
from .network_interface import NetworkInterface
from .network_page import NetworkPage
from .network_status import NetworkStatus
from .new_boot_source import NewBootSource
from .new_host import NewHost
from .new_host_placement_labels import NewHostPlacementLabels
from .new_instance_type import NewInstanceType
from .new_lifecycle_hook import NewLifecycleHook
from .new_network import NewNetwork
from .new_sandbox import NewSandbox
from .new_security_group import NewSecurityGroup
from .new_security_group_rule import NewSecurityGroupRule
from .new_storage_object import NewStorageObject
from .new_storage_pool import NewStoragePool
from .new_transfer import NewTransfer
from .new_vm import NewVm
from .new_vm_network import NewVmNetwork
from .new_vm_template import NewVmTemplate
from .placement_policy import PlacementPolicy
from .placement_policy_preferred_host_labels import PlacementPolicyPreferredHostLabels
from .placement_policy_required_host_labels import PlacementPolicyRequiredHostLabels
from .pool_host import PoolHost
from .process import Process
from .process_output import ProcessOutput
from .process_page import ProcessPage
from .process_signal import ProcessSignal
from .process_state import ProcessState
from .rate_limiter_config import RateLimiterConfig
from .register_lun_request import RegisterLunRequest
from .restore_backup_response import RestoreBackupResponse
from .restore_request import RestoreRequest
from .sandbox import Sandbox
from .sandbox_page import SandboxPage
from .sandbox_pool import SandboxPool
from .sandbox_pool_member_status import SandboxPoolMemberStatus
from .sandbox_pool_page import SandboxPoolPage
from .sandbox_pool_seed import SandboxPoolSeed
from .sandbox_status import SandboxStatus
from .scheduling_settings import SchedulingSettings
from .security_group import SecurityGroup
from .security_group_direction import SecurityGroupDirection
from .security_group_page import SecurityGroupPage
from .security_group_protocol import SecurityGroupProtocol
from .security_group_rule import SecurityGroupRule
from .signal_process_request import SignalProcessRequest
from .snapshot import Snapshot
from .snapshot_status import SnapshotStatus
from .storage_object import StorageObject
from .storage_object_page import StorageObjectPage
from .storage_object_type import StorageObjectType
from .storage_pool import StoragePool
from .storage_pool_page import StoragePoolPage
from .storage_pool_status import StoragePoolStatus
from .storage_pool_type import StoragePoolType
from .token_bucket import TokenBucket
from .transfer import Transfer
from .transfer_page import TransferPage
from .transfer_status import TransferStatus
from .transfer_type import TransferType
from .update_host_placement_request import UpdateHostPlacementRequest
from .update_host_placement_request_placement_labels import UpdateHostPlacementRequestPlacementLabels
from .update_host_request import UpdateHostRequest
from .update_lifecycle_hook import UpdateLifecycleHook
from .vhost_mode import VhostMode
from .vm import Vm
from .vm_disk import VmDisk
from .vm_image_preflight_check import VmImagePreflightCheck
from .vm_image_preflight_request import VmImagePreflightRequest
from .vm_image_preflight_response import VmImagePreflightResponse
from .vm_metrics import VmMetrics
from .vm_metrics_counters import VmMetricsCounters
from .vm_metrics_counters_additional_property import VmMetricsCountersAdditionalProperty
from .vm_migrate_request import VmMigrateRequest
from .vm_migrate_response import VmMigrateResponse
from .vm_page import VmPage
from .vm_resize_request import VmResizeRequest
from .vm_start_response import VmStartResponse
from .vm_status import VmStatus
from .vm_template import VmTemplate
from .vm_template_page import VmTemplatePage

__all__ = (
    "AcceleratorConfig",
    "AttachDiskRequest",
    "AttachHostRequest",
    "AttachPoolHostRequest",
    "AttachSecurityGroupRequest",
    "AuditAction",
    "AuditLog",
    "AuditLogPage",
    "AuditResourceType",
    "Backup",
    "BackupPage",
    "BackupStatus",
    "BackupType",
    "BootMode",
    "BootSource",
    "BootSourcePage",
    "CommitVmRequest",
    "CommitVmResponse",
    "ConfigureSandboxPoolRequest",
    "CopyBackupRequest",
    "CopyBackupResponse",
    "CreateBackupRequest",
    "CreateDiskRequest",
    "CreateDiskResponse",
    "CreateSandboxResponse",
    "CreateSnapshotRequest",
    "CreateVmResponse",
    "CreateVmTemplateFromVmRequest",
    "DeployHostRequest",
    "DiskResizeRequest",
    "ExecRequest",
    "ExecRequestEnv",
    "FileInfo",
    "FileKind",
    "ForkSandboxRequest",
    "HookExecution",
    "HookExecutionPage",
    "HookExecutionStatus",
    "HookScope",
    "Host",
    "HostEvacuateResponse",
    "HostGpu",
    "HostNumaNode",
    "HostPage",
    "HostPlacementLabels",
    "HostResourceCapacity",
    "HostStatus",
    "Hypervisor",
    "ImageBoot",
    "ImportToPoolRequest",
    "ImportToPoolResponse",
    "InstanceType",
    "InstanceTypePage",
    "InterfaceType",
    "IpAllocation",
    "Job",
    "JobStatus",
    "JobType",
    "LifecycleHook",
    "LifecycleHookPage",
    "MigrationMemoryMode",
    "MigrationOptions",
    "MigrationTimeoutAction",
    "Network",
    "NetworkHost",
    "NetworkInterface",
    "NetworkPage",
    "NetworkStatus",
    "NewBootSource",
    "NewHost",
    "NewHostPlacementLabels",
    "NewInstanceType",
    "NewLifecycleHook",
    "NewNetwork",
    "NewSandbox",
    "NewSecurityGroup",
    "NewSecurityGroupRule",
    "NewStorageObject",
    "NewStoragePool",
    "NewTransfer",
    "NewVm",
    "NewVmNetwork",
    "NewVmTemplate",
    "PlacementPolicy",
    "PlacementPolicyPreferredHostLabels",
    "PlacementPolicyRequiredHostLabels",
    "PoolHost",
    "Process",
    "ProcessOutput",
    "ProcessPage",
    "ProcessSignal",
    "ProcessState",
    "RateLimiterConfig",
    "RegisterLunRequest",
    "RestoreBackupResponse",
    "RestoreRequest",
    "Sandbox",
    "SandboxPage",
    "SandboxPool",
    "SandboxPoolMemberStatus",
    "SandboxPoolPage",
    "SandboxPoolSeed",
    "SandboxStatus",
    "SchedulingSettings",
    "SecurityGroup",
    "SecurityGroupDirection",
    "SecurityGroupPage",
    "SecurityGroupProtocol",
    "SecurityGroupRule",
    "SignalProcessRequest",
    "Snapshot",
    "SnapshotStatus",
    "StorageObject",
    "StorageObjectPage",
    "StorageObjectType",
    "StoragePool",
    "StoragePoolPage",
    "StoragePoolStatus",
    "StoragePoolType",
    "TokenBucket",
    "Transfer",
    "TransferPage",
    "TransferStatus",
    "TransferType",
    "UpdateHostPlacementRequest",
    "UpdateHostPlacementRequestPlacementLabels",
    "UpdateHostRequest",
    "UpdateLifecycleHook",
    "VhostMode",
    "Vm",
    "VmDisk",
    "VmImagePreflightCheck",
    "VmImagePreflightRequest",
    "VmImagePreflightResponse",
    "VmMetrics",
    "VmMetricsCounters",
    "VmMetricsCountersAdditionalProperty",
    "VmMigrateRequest",
    "VmMigrateResponse",
    "VmPage",
    "VmResizeRequest",
    "VmStartResponse",
    "VmStatus",
    "VmTemplate",
    "VmTemplatePage",
)
