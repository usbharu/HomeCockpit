"use client";

import React from 'react';
import * as Tabs from '@radix-ui/react-tabs';
import * as Tooltip from '@radix-ui/react-tooltip';
import {
    Activity,
    Cable,
    ArrowRightLeft,
    Radar,
    Settings2,
} from 'lucide-react';

import { useManagerState } from "@/lib/use-manager-state";
import { SoftwareSettings } from "@/components/tabs/software-settings";
import DeviceSettings from "@/components/tabs/device-settings";
import MappingSettings from "@/components/tabs/mapping-settings";
import AdapterSettings from "@/components/tabs/adapter-settings";
import StatusPage from "@/components/tabs/status-page";
import { ManagerHelpTip } from "@/components/help-tip";


export default function ManagerTabs() {
    const {
        snapshot,
        runtimeError,
        busyAction,
        serialPortCandidates,
        serialPortScanError,
        isScanningSerialPorts,
        saveConfig,
        saveMcpConfig,
        startDcsBios,
        stopDcsBios,
        saveFalconBmsConfig,
        startFalconBms,
        stopFalconBms,
        refreshDevices,
        scanSerialPorts,
        saveDeviceEndpoints,
        saveDeviceRoleAssignments,
        saveAdapterMappings,
        previewAdapterProfile,
        saveAdapterProfile,
        startLearn,
        cancelLearn,
        triggerRoleInput,
    } = useManagerState();

    const tabs = [
        {
            id: 'software',
            label: 'ソフトウェア接続',
            icon: Cable,
            content: (
                <SoftwareSettings
                    config={snapshot.dcsbiosConfig}
                    mcpConfig={snapshot.mcpConfig}
                    mcpStatus={snapshot.mcpStatus}
                    onSaveMcp={saveMcpConfig}
                    status={snapshot.dcsbiosStatus}
                    falconBmsConfig={snapshot.falconBmsConfig}
                    falconBmsStatus={snapshot.falconBmsStatus}
                    busyAction={busyAction}
                    runtimeError={runtimeError}
                    onSave={saveConfig}
                    onStart={startDcsBios}
                    onStop={stopDcsBios}
                    onSaveFalconBms={saveFalconBmsConfig}
                    onStartFalconBms={startFalconBms}
                    onStopFalconBms={stopFalconBms}
                />
            ),
        },
        {
            id: 'device',
            label: 'デバイス設定',
            icon: Radar,
            content: (
                <DeviceSettings
                    devices={snapshot.devices}
                    deviceEndpoints={snapshot.deviceEndpoints}
                    deviceRoleAssignments={snapshot.deviceRoleAssignments}
                    roleDefinitions={snapshot.roleDefinitions}
                    serialPortCandidates={serialPortCandidates}
                    serialPortScanError={serialPortScanError}
                    isScanningSerialPorts={isScanningSerialPorts}
                    busyAction={busyAction}
                    onRefresh={refreshDevices}
                    onScanSerialPorts={scanSerialPorts}
                    onSaveEndpoints={saveDeviceEndpoints}
                    onSaveDeviceRoleAssignments={saveDeviceRoleAssignments}
                />
            ),
        },
        {
            id: 'mapping',
            label: 'マッピング',
            icon: ArrowRightLeft,
            content: (
                <MappingSettings
                    devices={snapshot.devices}
                    roleDefinitions={snapshot.roleDefinitions}
                    deviceRoleAssignments={snapshot.deviceRoleAssignments}
                    learnSession={snapshot.learnSession}
                    busyAction={busyAction}
                    onSaveDeviceRoleAssignments={saveDeviceRoleAssignments}
                    onTriggerRoleInput={triggerRoleInput}
                    onStartLearn={startLearn}
                    onCancelLearn={cancelLearn}
                />
            ),
        },
        {
            id: 'adapter',
            label: 'Adapter設定',
            icon: Settings2,
            content: (
                <AdapterSettings
                    dcsbiosStatus={snapshot.dcsbiosStatus}
                    falconBmsStatus={snapshot.falconBmsStatus}
                    adapterCatalog={snapshot.adapterCatalog}
                    adapterMappings={snapshot.adapterMappings}
                    roleDefinitions={snapshot.roleDefinitions}
                    busyAction={busyAction}
                    onSaveAdapterMappings={saveAdapterMappings}
                    onPreviewAdapterProfile={previewAdapterProfile}
                    onSaveAdapterProfile={saveAdapterProfile}
                />
            ),
        },
        {
            id: 'status',
            label: 'ログ',
            icon: Activity,
            content: (
                <StatusPage
                    logs={snapshot.logs}
                    status={snapshot.dcsbiosStatus}
                    falconBmsStatus={snapshot.falconBmsStatus}
                />
            ),
        },
    ];

    return (
        <Tooltip.Provider delayDuration={250}>
        <Tabs.Root defaultValue="software" className="flex h-screen flex-col bg-gray-50 text-gray-900">
            <header className="z-10 border-b border-gray-200 bg-white shadow-sm">
                <div className="flex items-center justify-between px-6 pt-5">
                    <div>
                        <p className="text-xs uppercase tracking-[0.35em] text-gray-400">HomeCockpit Manager</p>
                        <h1 className="text-2xl font-semibold text-gray-900">接続管理コンソール</h1>
                    </div>
                    <div className="flex items-center gap-2">
                        <div className="flex items-center gap-1.5 rounded-full border border-gray-200 bg-gray-100 px-3 py-1.5 text-sm text-gray-700">
                            <span className="text-xs text-gray-500">DCS-BIOS</span>
                            <span className="capitalize">{snapshot.dcsbiosStatus.connectionState}</span>
                            <ManagerHelpTip tipKey="headerDcsConnection" side="left" />
                        </div>
                        <div className="flex items-center gap-1.5 rounded-full border border-gray-200 bg-gray-100 px-3 py-1.5 text-sm text-gray-700">
                            <span className="text-xs text-gray-500">Falcon BMS</span>
                            <span className="capitalize">{snapshot.falconBmsStatus.connectionState}</span>
                            <ManagerHelpTip tipKey="headerFalconBmsConnection" side="left" />
                        </div>
                    </div>
                </div>
                <Tabs.List className="flex px-6 pt-2 -mb-px">
                    {tabs.map(tab => {
                        const Icon = tab.icon;
                        return (
                            <Tabs.Trigger
                                key={tab.id}
                                value={tab.id}
                                className="flex items-center space-x-2 border-b-2 px-4 py-3 text-sm font-medium transition-colors
                data-[state=active]:border-blue-600 data-[state=active]:text-blue-600
                data-[state=inactive]:border-transparent data-[state=inactive]:text-gray-500 hover:text-gray-800 hover:border-gray-300
                focus:outline-none focus-visible:ring-2 focus-visible:ring-offset-2 focus-visible:ring-blue-500"
                            >
                                <Icon size={18} />
                                <span>{tab.label}</span>
                            </Tabs.Trigger>
                        );
                    })}
                </Tabs.List>
            </header>
            <main className="flex-1 overflow-hidden">
                {tabs.map(tab => (
                    <Tabs.Content
                        key={tab.id}
                        value={tab.id}
                        forceMount={tab.id === 'mapping' ? true : undefined}
                        className="h-full data-[state=inactive]:hidden focus:outline-none"
                    >
                        {tab.content}
                    </Tabs.Content>
                ))}
            </main>
        </Tabs.Root>
        </Tooltip.Provider>
    );
}
