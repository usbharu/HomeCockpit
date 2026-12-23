"use client";

import React from 'react';

import { ManagerHelpTip } from "@/components/help-tip";
import type { DcsBiosStatus, FalconBmsStatus, ManagerLogEntry } from "@/lib/manager-types";

type StatusPageProps = {
    logs: ManagerLogEntry[];
    status: DcsBiosStatus;
    falconBmsStatus: FalconBmsStatus;
};

export const StatusPage = ({ logs, status, falconBmsStatus }: StatusPageProps) => {
    const getLevelColor = (level: string) => {
        switch(level) {
            case 'SUCCESS': return 'text-emerald-300';
            case 'WARN': return 'text-amber-300';
            case 'ERROR': return 'text-rose-300';
            default: return 'text-slate-300';
        }
    };

    const lastPacketLabel = status.lastPacketAt
        ? new Date(status.lastPacketAt).toLocaleTimeString()
        : "なし";
    const lastFalconBmsUpdateLabel = falconBmsStatus.lastUpdateAt
        ? new Date(falconBmsStatus.lastUpdateAt).toLocaleTimeString()
        : "なし";

    return (
        <div className="h-full overflow-y-auto p-8">
            <div className="mx-auto flex max-w-7xl flex-col gap-6">
                <div className="space-y-3">
                    <h3 className="text-lg font-semibold text-gray-800">リアルタイムログ</h3>
                    <p className="flex flex-wrap items-center gap-2 rounded-lg border border-gray-200 bg-white px-4 py-3 text-sm text-gray-700 shadow-sm">
                        <span className="inline-flex items-center gap-1 font-medium text-gray-900">
                          DCS-BIOS サマリー
                          <ManagerHelpTip tipKey="logDcsSummary" />
                        </span>
                        <span className="text-gray-400">·</span>
                        {" "}
                        <span className="capitalize">{status.connectionState}</span>
                        {" · "}
                        受信 {status.totalPackets} パケット
                        {" · "}
                        最終受信 {lastPacketLabel}
                    </p>
                    <p className="flex flex-wrap items-center gap-2 rounded-lg border border-gray-200 bg-white px-4 py-3 text-sm text-gray-700 shadow-sm">
                        <span className="inline-flex items-center gap-1 font-medium text-gray-900">
                          Falcon BMS サマリー
                          <ManagerHelpTip tipKey="logFalconBmsSummary" />
                        </span>
                        <span className="text-gray-400">·</span>
                        {" "}
                        <span className="capitalize">{falconBmsStatus.connectionState}</span>
                        {" · "}
                        読み取り {falconBmsStatus.totalUpdates} 回
                        {" · "}
                        最終更新 {lastFalconBmsUpdateLabel}
                        {" · "}
                        機体 {falconBmsStatus.aircraftName ?? "未取得"}
                    </p>
                </div>
                <div className="min-h-[32rem] flex-1">
                    <div className="h-[calc(100vh-16rem)] min-h-[32rem] overflow-y-auto rounded-lg border border-gray-200 bg-gray-900 p-4 font-mono text-sm text-white shadow-sm">
                        {logs.length === 0 ? (
                            <p className="text-gray-500">ログはまだありません。</p>
                        ) : (
                            logs.map((log) => (
                                <p key={log.id} className="border-b border-white/5 py-2 last:border-b-0">
                                    <span className="text-gray-500">
                                        {new Date(log.at).toLocaleTimeString()}
                                    </span>
                                    <span className={`ml-2 font-bold ${getLevelColor(log.level)}`}>[{log.level}]</span>
                                    <span className="ml-2 text-gray-400">{log.source}</span>
                                    <span className="ml-2">{log.message}</span>
                                </p>
                            ))
                        )}
                    </div>
                </div>
            </div>
        </div>
    );
};

export default StatusPage;
