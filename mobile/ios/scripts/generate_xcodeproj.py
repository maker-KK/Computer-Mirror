#!/usr/bin/env python3
"""Deterministic stdlib-only Xcode project generator for ComputerMirrorMobile."""

from __future__ import annotations

import hashlib
import os
from pathlib import Path

IOS_ROOT = Path(__file__).resolve().parent.parent
PROJ_DIR = IOS_ROOT / "ComputerMirrorMobile.xcodeproj"
SCHEME_DIR = PROJ_DIR / "xcshareddata" / "xcschemes"

TEAM_ID = os.environ.get("APPLE_TEAM_ID", "").strip()
APP_BUNDLE_ID = os.environ.get("APP_BUNDLE_ID", "com.example.computermirror").strip()
TEST_BUNDLE_ID = f"{APP_BUNDLE_ID}.tests"
DEPLOYMENT_TARGET = "17.0"
MARKETING_VERSION = "1.0.0"
BUILD_NUMBER = "4"


def uid(label: str) -> str:
    return hashlib.md5(f"cm-ios:{label}".encode("utf-8")).hexdigest()[:24].upper()


def q(val: str) -> str:
    if val and all(c.isalnum() or c in "_./" for c in val):
        return val
    escaped = val.replace("\\", "\\\\").replace('"', '\\"')
    return f'"{escaped}"'


def main() -> None:
    app_sources = [
        ("ComputerMirrorMobile/App/ComputerMirrorMobileApp.swift", "sourcecode.swift"),
        ("ComputerMirrorMobile/Models/HostProfile.swift", "sourcecode.swift"),
        ("ComputerMirrorMobile/Services/KeychainStore.swift", "sourcecode.swift"),
        ("ComputerMirrorMobile/Services/Localization.swift", "sourcecode.swift"),
        ("ComputerMirrorMobile/Engine/MirrorSessionController.swift", "sourcecode.swift"),
        ("ComputerMirrorMobile/Engine/AiAgentController.swift", "sourcecode.swift"),
        ("ComputerMirrorMobile/Engine/SpeechRecognizer.swift", "sourcecode.swift"),
        ("ComputerMirrorMobile/Views/MetalVideoView.swift", "sourcecode.swift"),
        ("ComputerMirrorMobile/Views/KeyboardBridgeView.swift", "sourcecode.swift"),
        ("ComputerMirrorMobile/Views/HostListView.swift", "sourcecode.swift"),
        ("ComputerMirrorMobile/Views/HostEditSheet.swift", "sourcecode.swift"),
        ("ComputerMirrorMobile/Views/SettingsView.swift", "sourcecode.swift"),
        ("ComputerMirrorMobile/Views/RemoteSessionView.swift", "sourcecode.swift"),
        ("ComputerMirrorMobile/Views/AiAgentPanelView.swift", "sourcecode.swift"),
        ("ComputerMirrorMobile/Native/CMNativeMedia.m", "sourcecode.c.objc"),
    ]
    app_headers = [
        ("ComputerMirrorMobile/Native/CMNativeMedia.h", "sourcecode.c.h"),
        ("ComputerMirrorMobile/Native/ComputerMirrorMobile-Bridging-Header.h", "sourcecode.c.h"),
        ("cm-ios-core/include/cm_ios_core.h", "sourcecode.c.h"),
    ]
    app_resources = [
        ("ComputerMirrorMobile/Resources/Assets.xcassets", "folder.assetcatalog"),
        ("ComputerMirrorMobile/Resources/PrivacyInfo.xcprivacy", "text.xml"),
    ]
    info_plist_ref = ("ComputerMirrorMobile/Resources/Info.plist", "text.plist.xml")
    test_sources = [
        ("ComputerMirrorMobileTests/ComputerMirrorMobileTests.swift", "sourcecode.swift"),
    ]
    system_frameworks = [
        "AVFoundation.framework",
        "AudioToolbox.framework",
        "CoreGraphics.framework",
        "CoreImage.framework",
        "CoreMedia.framework",
        "CoreVideo.framework",
        "Foundation.framework",
        "ImageIO.framework",
        "LocalAuthentication.framework",
        "Metal.framework",
        "MetalKit.framework",
        "Security.framework",
        "Speech.framework",
        "UIKit.framework",
        "UniformTypeIdentifiers.framework",
        "VideoToolbox.framework",
    ]
    xcframework_path = "Frameworks/CmIosCore.xcframework"

    file_refs: list[str] = []
    build_files: list[str] = []
    app_src_build_ids: list[str] = []
    app_res_build_ids: list[str] = []
    app_fw_build_ids: list[str] = []
    test_src_build_ids: list[str] = []

    def add_ref(rel_path: str, file_type: str, source_tree: str = "<group>") -> str:
        rid = uid(f"ref:{rel_path}")
        name = Path(rel_path).name
        file_refs.append(
            f'\t\t{rid} /* {name} */ = {{isa = PBXFileReference; '
            f'lastKnownFileType = {file_type}; name = {q(name)}; '
            f'path = {q(rel_path)}; sourceTree = {q(source_tree)}; }};'
        )
        return rid

    def add_build_file(ref_id: str, label: str) -> str:
        bid = uid(f"bf:{label}")
        build_files.append(
            f"\t\t{bid} /* {Path(label).name} */ = {{isa = PBXBuildFile; fileRef = {ref_id} /* {Path(label).name} */; }};"
        )
        return bid

    src_group_children: list[str] = []
    for rel, ftype in app_sources:
        rid = add_ref(rel, ftype)
        src_group_children.append(rid)
        app_src_build_ids.append(add_build_file(rid, f"app_src:{rel}"))

    for rel, ftype in app_headers:
        src_group_children.append(add_ref(rel, ftype))

    for rel, ftype in app_resources:
        rid = add_ref(rel, ftype)
        src_group_children.append(rid)
        app_res_build_ids.append(add_build_file(rid, f"app_res:{rel}"))

    info_plist_id = add_ref(*info_plist_ref)
    src_group_children.append(info_plist_id)

    test_group_children: list[str] = []
    for rel, ftype in test_sources:
        rid = add_ref(rel, ftype)
        test_group_children.append(rid)
        test_src_build_ids.append(add_build_file(rid, f"test_src:{rel}"))

    fw_group_children: list[str] = []
    xcfw_rid = add_ref(xcframework_path, "wrapper.xcframework")
    fw_group_children.append(xcfw_rid)
    app_fw_build_ids.append(add_build_file(xcfw_rid, f"fw:{xcframework_path}"))

    for fw in system_frameworks:
        rid = add_ref(f"System/Library/Frameworks/{fw}", "wrapper.framework", "SDKROOT")
        fw_group_children.append(rid)
        app_fw_build_ids.append(add_build_file(rid, f"fw:{fw}"))

    app_product_id = uid("prod:app")
    test_product_id = uid("prod:test")
    file_refs.append(
        f'\t\t{app_product_id} /* ComputerMirrorMobile.app */ = {{isa = PBXFileReference; '
        f'explicitFileType = wrapper.application; includeInIndex = 0; '
        f'path = ComputerMirrorMobile.app; sourceTree = BUILT_PRODUCTS_DIR; }};'
    )
    file_refs.append(
        f'\t\t{test_product_id} /* ComputerMirrorMobileTests.xctest */ = {{isa = PBXFileReference; '
        f'explicitFileType = wrapper.cfbundle; includeInIndex = 0; '
        f'path = ComputerMirrorMobileTests.xctest; sourceTree = BUILT_PRODUCTS_DIR; }};'
    )

    main_group_id = uid("grp:main")
    src_group_id = uid("grp:app")
    test_group_id = uid("grp:tests")
    fw_group_id = uid("grp:frameworks")
    prod_group_id = uid("grp:products")

    app_src_phase = uid("phase:app:sources")
    app_fw_phase = uid("phase:app:frameworks")
    app_res_phase = uid("phase:app:resources")
    test_src_phase = uid("phase:test:sources")
    test_fw_phase = uid("phase:test:frameworks")
    test_res_phase = uid("phase:test:resources")

    app_target_id = uid("target:app")
    test_target_id = uid("target:test")
    dep_id = uid("dep:test->app")
    proxy_id = uid("proxy:test->app")
    project_id = uid("project:root")

    proj_cfg_debug = uid("cfg:proj:debug")
    proj_cfg_release = uid("cfg:proj:release")
    proj_cfg_list = uid("cfglist:proj")
    app_cfg_debug = uid("cfg:app:debug")
    app_cfg_release = uid("cfg:app:release")
    app_cfg_list = uid("cfglist:app")
    test_cfg_debug = uid("cfg:test:debug")
    test_cfg_release = uid("cfg:test:release")
    test_cfg_list = uid("cfglist:test")

    def fmt_list(ids: list[str]) -> str:
        return "\n".join(f"\t\t\t\t{i}," for i in ids)

    pbx = f"""// !$*UTF8*$!
{{
	archiveVersion = 1;
	classes = {{
	}};
	objectVersion = 56;
	objects = {{

/* Begin PBXBuildFile section */
{chr(10).join(build_files)}
/* End PBXBuildFile section */

/* Begin PBXContainerItemProxy section */
		{proxy_id} /* PBXContainerItemProxy */ = {{
			isa = PBXContainerItemProxy;
			containerPortal = {project_id} /* Project object */;
			proxyType = 1;
			remoteGlobalIDString = {app_target_id};
			remoteInfo = ComputerMirrorMobile;
		}};
/* End PBXContainerItemProxy section */

/* Begin PBXFileReference section */
{chr(10).join(file_refs)}
/* End PBXFileReference section */

/* Begin PBXFrameworksBuildPhase section */
		{app_fw_phase} /* Frameworks */ = {{
			isa = PBXFrameworksBuildPhase;
			buildActionMask = 2147483647;
			files = (
{fmt_list(app_fw_build_ids)}
			);
			runOnlyForDeploymentPostprocessing = 0;
		}};
		{test_fw_phase} /* Frameworks */ = {{
			isa = PBXFrameworksBuildPhase;
			buildActionMask = 2147483647;
			files = (
			);
			runOnlyForDeploymentPostprocessing = 0;
		}};
/* End PBXFrameworksBuildPhase section */

/* Begin PBXGroup section */
		{main_group_id} = {{
			isa = PBXGroup;
			children = (
				{src_group_id} /* ComputerMirrorMobile */,
				{test_group_id} /* ComputerMirrorMobileTests */,
				{fw_group_id} /* Frameworks */,
				{prod_group_id} /* Products */,
			);
			sourceTree = "<group>";
		}};
		{src_group_id} /* ComputerMirrorMobile */ = {{
			isa = PBXGroup;
			children = (
{fmt_list(src_group_children)}
			);
			name = ComputerMirrorMobile;
			sourceTree = "<group>";
		}};
		{test_group_id} /* ComputerMirrorMobileTests */ = {{
			isa = PBXGroup;
			children = (
{fmt_list(test_group_children)}
			);
			name = ComputerMirrorMobileTests;
			sourceTree = "<group>";
		}};
		{fw_group_id} /* Frameworks */ = {{
			isa = PBXGroup;
			children = (
{fmt_list(fw_group_children)}
			);
			name = Frameworks;
			sourceTree = "<group>";
		}};
		{prod_group_id} /* Products */ = {{
			isa = PBXGroup;
			children = (
				{app_product_id} /* ComputerMirrorMobile.app */,
				{test_product_id} /* ComputerMirrorMobileTests.xctest */,
			);
			name = Products;
			sourceTree = "<group>";
		}};
/* End PBXGroup section */

/* Begin PBXNativeTarget section */
		{app_target_id} /* ComputerMirrorMobile */ = {{
			isa = PBXNativeTarget;
			buildConfigurationList = {app_cfg_list} /* Build configuration list for PBXNativeTarget "ComputerMirrorMobile" */;
			buildPhases = (
				{app_src_phase} /* Sources */,
				{app_fw_phase} /* Frameworks */,
				{app_res_phase} /* Resources */,
			);
			buildRules = (
			);
			dependencies = (
			);
			name = ComputerMirrorMobile;
			productName = ComputerMirrorMobile;
			productReference = {app_product_id} /* ComputerMirrorMobile.app */;
			productType = "com.apple.product-type.application";
		}};
		{test_target_id} /* ComputerMirrorMobileTests */ = {{
			isa = PBXNativeTarget;
			buildConfigurationList = {test_cfg_list} /* Build configuration list for PBXNativeTarget "ComputerMirrorMobileTests" */;
			buildPhases = (
				{test_src_phase} /* Sources */,
				{test_fw_phase} /* Frameworks */,
				{test_res_phase} /* Resources */,
			);
			buildRules = (
			);
			dependencies = (
				{dep_id} /* PBXTargetDependency */,
			);
			name = ComputerMirrorMobileTests;
			productName = ComputerMirrorMobileTests;
			productReference = {test_product_id} /* ComputerMirrorMobileTests.xctest */;
			productType = "com.apple.product-type.bundle.unit-test";
		}};
/* End PBXNativeTarget section */

/* Begin PBXProject section */
		{project_id} /* Project object */ = {{
			isa = PBXProject;
			attributes = {{
				BuildIndependentTargetsInParallel = 1;
				LastSwiftUpdateCheck = 1600;
				LastUpgradeCheck = 1600;
				TargetAttributes = {{
					{app_target_id} = {{
						CreatedOnToolsVersion = 16.0;
						DevelopmentTeam = {TEAM_ID};
						ProvisioningStyle = Automatic;
					}};
					{test_target_id} = {{
						CreatedOnToolsVersion = 16.0;
						DevelopmentTeam = {TEAM_ID};
						ProvisioningStyle = Automatic;
						TestTargetID = {app_target_id};
					}};
				}};
			}};
			buildConfigurationList = {proj_cfg_list} /* Build configuration list for PBXProject "ComputerMirrorMobile" */;
			compatibilityVersion = "Xcode 14.0";
			developmentRegion = en;
			hasScannedForEncodings = 0;
			knownRegions = (
				en,
				ko,
				Base,
			);
			mainGroup = {main_group_id};
			productRefGroup = {prod_group_id} /* Products */;
			projectDirPath = "";
			projectRoot = "";
			targets = (
				{app_target_id} /* ComputerMirrorMobile */,
				{test_target_id} /* ComputerMirrorMobileTests */,
			);
		}};
/* End PBXProject section */

/* Begin PBXResourcesBuildPhase section */
		{app_res_phase} /* Resources */ = {{
			isa = PBXResourcesBuildPhase;
			buildActionMask = 2147483647;
			files = (
{fmt_list(app_res_build_ids)}
			);
			runOnlyForDeploymentPostprocessing = 0;
		}};
		{test_res_phase} /* Resources */ = {{
			isa = PBXResourcesBuildPhase;
			buildActionMask = 2147483647;
			files = (
			);
			runOnlyForDeploymentPostprocessing = 0;
		}};
/* End PBXResourcesBuildPhase section */

/* Begin PBXSourcesBuildPhase section */
		{app_src_phase} /* Sources */ = {{
			isa = PBXSourcesBuildPhase;
			buildActionMask = 2147483647;
			files = (
{fmt_list(app_src_build_ids)}
			);
			runOnlyForDeploymentPostprocessing = 0;
		}};
		{test_src_phase} /* Sources */ = {{
			isa = PBXSourcesBuildPhase;
			buildActionMask = 2147483647;
			files = (
{fmt_list(test_src_build_ids)}
			);
			runOnlyForDeploymentPostprocessing = 0;
		}};
/* End PBXSourcesBuildPhase section */

/* Begin PBXTargetDependency section */
		{dep_id} /* PBXTargetDependency */ = {{
			isa = PBXTargetDependency;
			target = {app_target_id} /* ComputerMirrorMobile */;
			targetProxy = {proxy_id} /* PBXContainerItemProxy */;
		}};
/* End PBXTargetDependency section */

/* Begin XCBuildConfiguration section */
		{proj_cfg_debug} /* Debug */ = {{
			isa = XCBuildConfiguration;
			buildSettings = {{
				ALWAYS_SEARCH_USER_PATHS = NO;
				CLANG_ENABLE_MODULES = YES;
				CLANG_ENABLE_OBJC_ARC = YES;
				COPY_PHASE_STRIP = NO;
				DEBUG_INFORMATION_FORMAT = dwarf;
				ENABLE_DEBUG_DYLIB = NO;
				ENABLE_STRICT_OBJC_MSGSEND = YES;
				ENABLE_TESTABILITY = YES;
				ENABLE_USER_SCRIPT_SANDBOXING = NO;
				IPHONEOS_DEPLOYMENT_TARGET = {DEPLOYMENT_TARGET};
				MTL_ENABLE_DEBUG_INFO = INCLUDE_SOURCE;
				ONLY_ACTIVE_ARCH = YES;
				SDKROOT = iphoneos;
				SWIFT_ACTIVE_COMPILATION_CONDITIONS = "DEBUG $(inherited)";
				SWIFT_OPTIMIZATION_LEVEL = "-Onone";
			}};
			name = Debug;
		}};
		{proj_cfg_release} /* Release */ = {{
			isa = XCBuildConfiguration;
			buildSettings = {{
				ALWAYS_SEARCH_USER_PATHS = NO;
				CLANG_ENABLE_MODULES = YES;
				CLANG_ENABLE_OBJC_ARC = YES;
				COPY_PHASE_STRIP = NO;
				DEBUG_INFORMATION_FORMAT = "dwarf-with-dsym";
				ENABLE_NS_ASSERTIONS = NO;
				ENABLE_DEBUG_DYLIB = NO;
				ENABLE_STRICT_OBJC_MSGSEND = YES;
				ENABLE_USER_SCRIPT_SANDBOXING = NO;
				IPHONEOS_DEPLOYMENT_TARGET = {DEPLOYMENT_TARGET};
				MTL_ENABLE_DEBUG_INFO = NO;
				SDKROOT = iphoneos;
				SWIFT_COMPILATION_MODE = wholemodule;
				VALIDATE_PRODUCT = YES;
			}};
			name = Release;
		}};
		{app_cfg_debug} /* Debug */ = {{
			isa = XCBuildConfiguration;
			buildSettings = {{
				ASSETCATALOG_COMPILER_APPICON_NAME = AppIcon;
				CODE_SIGN_STYLE = Automatic;
				CURRENT_PROJECT_VERSION = {BUILD_NUMBER};
				DEVELOPMENT_TEAM = {TEAM_ID};
				ENABLE_DEBUG_DYLIB = NO;
				GENERATE_INFOPLIST_FILE = NO;
				HEADER_SEARCH_PATHS = (
					"$(inherited)",
				);
				INFOPLIST_FILE = ComputerMirrorMobile/Resources/Info.plist;
				LD_RUNPATH_SEARCH_PATHS = (
					"$(inherited)",
					"@executable_path/Frameworks",
				);
				MARKETING_VERSION = {MARKETING_VERSION};
				OTHER_LDFLAGS = (
					"$(inherited)",
					"-ObjC",
				);
				PRODUCT_BUNDLE_IDENTIFIER = {APP_BUNDLE_ID};
				PRODUCT_NAME = "$(TARGET_NAME)";
				SUPPORTED_PLATFORMS = "iphoneos iphonesimulator";
				SWIFT_EMIT_LOC_STRINGS = YES;
				SWIFT_OBJC_BRIDGING_HEADER = "ComputerMirrorMobile/Native/ComputerMirrorMobile-Bridging-Header.h";
				SWIFT_VERSION = 5.0;
				TARGETED_DEVICE_FAMILY = "1,2";
			}};
			name = Debug;
		}};
		{app_cfg_release} /* Release */ = {{
			isa = XCBuildConfiguration;
			buildSettings = {{
				ASSETCATALOG_COMPILER_APPICON_NAME = AppIcon;
				CODE_SIGN_STYLE = Automatic;
				CURRENT_PROJECT_VERSION = {BUILD_NUMBER};
				DEVELOPMENT_TEAM = {TEAM_ID};
				ENABLE_DEBUG_DYLIB = NO;
				GENERATE_INFOPLIST_FILE = NO;
				HEADER_SEARCH_PATHS = (
					"$(inherited)",
				);
				INFOPLIST_FILE = ComputerMirrorMobile/Resources/Info.plist;
				LD_RUNPATH_SEARCH_PATHS = (
					"$(inherited)",
					"@executable_path/Frameworks",
				);
				MARKETING_VERSION = {MARKETING_VERSION};
				OTHER_LDFLAGS = (
					"$(inherited)",
					"-ObjC",
				);
				PRODUCT_BUNDLE_IDENTIFIER = {APP_BUNDLE_ID};
				PRODUCT_NAME = "$(TARGET_NAME)";
				STRIP_SWIFT_SYMBOLS = YES;
				SUPPORTED_PLATFORMS = "iphoneos iphonesimulator";
				SWIFT_EMIT_LOC_STRINGS = YES;
				SWIFT_OBJC_BRIDGING_HEADER = "ComputerMirrorMobile/Native/ComputerMirrorMobile-Bridging-Header.h";
				SWIFT_VERSION = 5.0;
				TARGETED_DEVICE_FAMILY = "1,2";
			}};
			name = Release;
		}};
		{test_cfg_debug} /* Debug */ = {{
			isa = XCBuildConfiguration;
			buildSettings = {{
				BUNDLE_LOADER = "$(TEST_HOST)";
				CODE_SIGN_STYLE = Automatic;
				CURRENT_PROJECT_VERSION = {BUILD_NUMBER};
				DEVELOPMENT_TEAM = {TEAM_ID};
				GENERATE_INFOPLIST_FILE = YES;
				MARKETING_VERSION = {MARKETING_VERSION};
				PRODUCT_BUNDLE_IDENTIFIER = {TEST_BUNDLE_ID};
				PRODUCT_NAME = "$(TARGET_NAME)";
				SUPPORTED_PLATFORMS = "iphoneos iphonesimulator";
				SWIFT_VERSION = 5.0;
				TARGETED_DEVICE_FAMILY = "1,2";
				TEST_HOST = "$(BUILT_PRODUCTS_DIR)/ComputerMirrorMobile.app/ComputerMirrorMobile";
			}};
			name = Debug;
		}};
		{test_cfg_release} /* Release */ = {{
			isa = XCBuildConfiguration;
			buildSettings = {{
				BUNDLE_LOADER = "$(TEST_HOST)";
				CODE_SIGN_STYLE = Automatic;
				CURRENT_PROJECT_VERSION = {BUILD_NUMBER};
				DEVELOPMENT_TEAM = {TEAM_ID};
				GENERATE_INFOPLIST_FILE = YES;
				MARKETING_VERSION = {MARKETING_VERSION};
				PRODUCT_BUNDLE_IDENTIFIER = {TEST_BUNDLE_ID};
				PRODUCT_NAME = "$(TARGET_NAME)";
				SUPPORTED_PLATFORMS = "iphoneos iphonesimulator";
				SWIFT_VERSION = 5.0;
				TARGETED_DEVICE_FAMILY = "1,2";
				TEST_HOST = "$(BUILT_PRODUCTS_DIR)/ComputerMirrorMobile.app/ComputerMirrorMobile";
			}};
			name = Release;
		}};
/* End XCBuildConfiguration section */

/* Begin XCConfigurationList section */
		{proj_cfg_list} /* Build configuration list for PBXProject "ComputerMirrorMobile" */ = {{
			isa = XCConfigurationList;
			buildConfigurations = (
				{proj_cfg_debug} /* Debug */,
				{proj_cfg_release} /* Release */,
			);
			defaultConfigurationIsVisible = 0;
			defaultConfigurationName = Release;
		}};
		{app_cfg_list} /* Build configuration list for PBXNativeTarget "ComputerMirrorMobile" */ = {{
			isa = XCConfigurationList;
			buildConfigurations = (
				{app_cfg_debug} /* Debug */,
				{app_cfg_release} /* Release */,
			);
			defaultConfigurationIsVisible = 0;
			defaultConfigurationName = Release;
		}};
		{test_cfg_list} /* Build configuration list for PBXNativeTarget "ComputerMirrorMobileTests" */ = {{
			isa = XCConfigurationList;
			buildConfigurations = (
				{test_cfg_debug} /* Debug */,
				{test_cfg_release} /* Release */,
			);
			defaultConfigurationIsVisible = 0;
			defaultConfigurationName = Release;
		}};
/* End XCConfigurationList section */
	}};
	rootObject = {project_id} /* Project object */;
}}
"""

    SCHEME_DIR.mkdir(parents=True, exist_ok=True)
    (PROJ_DIR / "project.pbxproj").write_bytes(pbx.replace("\r\n", "\n").encode("utf-8"))

    scheme_xml = f"""<?xml version="1.0" encoding="UTF-8"?>
<Scheme
   LastUpgradeVersion = "1600"
   version = "1.7">
   <BuildAction
      parallelizeBuildables = "YES"
      buildImplicitDependencies = "YES">
      <BuildActionEntries>
         <BuildActionEntry
            buildForTesting = "YES"
            buildForRunning = "YES"
            buildForProfiling = "YES"
            buildForArchiving = "YES"
            buildForAnalyzing = "YES">
            <BuildableReference
               BuildableIdentifier = "primary"
               BlueprintIdentifier = "{app_target_id}"
               BuildableName = "ComputerMirrorMobile.app"
               BlueprintName = "ComputerMirrorMobile"
               ReferencedContainer = "container:ComputerMirrorMobile.xcodeproj">
            </BuildableReference>
         </BuildActionEntry>
      </BuildActionEntries>
   </BuildAction>
   <TestAction
      buildConfiguration = "Debug"
      selectedDebuggerIdentifier = "Xcode.DebuggerFoundation.Debugger.LLDB"
      selectedLauncherIdentifier = "Xcode.DebuggerFoundation.Launcher.LLDB"
      shouldUseLaunchSchemeArgsEnv = "YES">
      <Testables>
         <TestableReference
            skipped = "NO">
            <BuildableReference
               BuildableIdentifier = "primary"
               BlueprintIdentifier = "{test_target_id}"
               BuildableName = "ComputerMirrorMobileTests.xctest"
               BlueprintName = "ComputerMirrorMobileTests"
               ReferencedContainer = "container:ComputerMirrorMobile.xcodeproj">
            </BuildableReference>
         </TestableReference>
      </Testables>
   </TestAction>
   <LaunchAction
      buildConfiguration = "Debug"
      selectedDebuggerIdentifier = "Xcode.DebuggerFoundation.Debugger.LLDB"
      selectedLauncherIdentifier = "Xcode.DebuggerFoundation.Launcher.LLDB"
      launchStyle = "0"
      useCustomWorkingDirectory = "NO"
      ignoresPersistentStateOnLaunch = "NO"
      debugDocumentVersioning = "YES"
      allowLocationSimulation = "YES">
      <BuildableProductRunnable
         runnableDebuggingMode = "0">
         <BuildableReference
            BuildableIdentifier = "primary"
            BlueprintIdentifier = "{app_target_id}"
            BuildableName = "ComputerMirrorMobile.app"
            BlueprintName = "ComputerMirrorMobile"
            ReferencedContainer = "container:ComputerMirrorMobile.xcodeproj">
         </BuildableReference>
      </BuildableProductRunnable>
   </LaunchAction>
   <ArchiveAction
      buildConfiguration = "Release"
      revealArchiveInOrganizer = "YES">
   </ArchiveAction>
</Scheme>
"""
    (SCHEME_DIR / "ComputerMirrorMobile.xcscheme").write_bytes(scheme_xml.replace("\r\n", "\n").encode("utf-8"))
    print(f"Generated {PROJ_DIR / 'project.pbxproj'}")
    print(f"Generated {SCHEME_DIR / 'ComputerMirrorMobile.xcscheme'}")


if __name__ == "__main__":
    main()
