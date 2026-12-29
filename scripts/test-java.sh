#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
tar cf - android-common/src android-common/tests \
  phone-vd-host/src/io/local/vdhost/CaptureGuard.java phone-vd-host/tests/CaptureGuardTest.java \
  phone-vd-host/src/io/local/vdhost/BubbleInsets.java phone-vd-host/tests/BubbleInsetsTest.java \
  phone-bridge/src/io/local/phonebridge/MiniJson.java phone-capture/src/io/local/phonecapture/ShareQueue.java \
  phone-bridge/src_root/io/local/phonebridge/{ApprovalPrompt,ApprovalReceiver}.java phone-bridge/tests/ApprovalPromptTest.java \
  android-common/stubs phone-bridge/stubs \
  phone-bridge/src_root/io/local/phonebridge/ApprovalNotifications.java phone-bridge/tests/ApprovalNotificationsTest.java \
  phone-vd-host/stubs phone-vd-host/helper/PeerIdentity.java \
  phone-vd-host/src/io/local/vdhost/{MiniJson,EditorTarget,ShellHelper,TaskInset}.java \
  phone-vd-host/tests/EditorTargetTest.java phone-capture/tests/ShareQueueTest.java |
  podman run --rm -i docker.io/library/eclipse-temurin:21-jdk-alpine sh -ec '
    cd /tmp
    tar xf -
    javac --release 11 -d classes $(find android-common phone-bridge phone-capture -name "*.java")
    java -cp classes io.local.phonemcp.ShellSessionTest
    java -cp classes io.local.phonebridge.ApprovalPromptTest
    java -cp classes io.local.phonebridge.ApprovalNotificationsTest
    java -cp classes io.local.phonecapture.ShareQueueTest
    javac --release 11 -d display $(find android-common/stubs phone-vd-host -name "*.java")
    java -cp display io.local.vdhost.CaptureGuardTest
    java -cp display io.local.vdhost.BubbleInsetsTest
    java -cp display io.local.vdhost.EditorTargetTest
  '
python3 phone-bridge/tests/run_shizuku_test.py
