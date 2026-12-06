import React, { useEffect, useState, useRef } from 'react';
import { X, ShieldCheck, ExternalLink, RotateCcw } from 'lucide-react';
import { request as invoke } from '../utils/request';
import { useTranslation } from 'react-i18next';
import { showToast } from './common/ToastContainer';
import {
  MOD_BUILD_BADGE,
  evaluateUpdateCheckDecision,
  resolveUpstreamReleaseUrl,
} from '../utils/updatePolicy';

interface UpdateInfo {
  has_update: boolean;
  latest_version: string;
  current_version: string;
  download_url: string;
  source?: string;
  proxy_url?: string;
  channel?: 'stable' | 'beta';
  updater_json_url?: string;
}

type UpdateState = 'checking' | 'notify_only' | 'error' | 'none';

interface UpdateNotificationProps {
  onClose: () => void;
  manualTrigger?: boolean;
  manualTriggerSeq?: number;
}

export const UpdateNotification: React.FC<UpdateNotificationProps> = ({
  onClose,
  manualTrigger = false,
  manualTriggerSeq = 0,
}) => {
  const { t } = useTranslation();
  const [updateInfo, setUpdateInfo] = useState<UpdateInfo | null>(null);
  const [isVisible, setIsVisible] = useState(false);
  const [isClosing, setIsClosing] = useState(false);
  const [updateState, setUpdateState] = useState<UpdateState>('checking');
  const lastManualTriggerSeq = useRef(manualTriggerSeq);

  useEffect(() => {
    void checkUpstreamOnly(manualTrigger);
  }, []);

  useEffect(() => {
    if (manualTriggerSeq === lastManualTriggerSeq.current) {
      return;
    }
    lastManualTriggerSeq.current = manualTriggerSeq;
    setUpdateState('checking');
    void checkUpstreamOnly(true);
  }, [manualTriggerSeq]);

  const checkUpstreamOnly = async (isManual: boolean = manualTrigger) => {
    try {
      const info = await invoke<UpdateInfo>('check_for_updates');
      const decision = evaluateUpdateCheckDecision(info, isManual);

      if (decision.action === 'silent_close') {
        onClose();
        return;
      }

      if (decision.action === 'up_to_date_toast') {
        showToast(
          `当前已基于最新上游版本 v${info.current_version}（${MOD_BUILD_BADGE}）`,
          'success',
        );
        onClose();
        return;
      }

      // Notify-only: never download or overwrite the local modded binary.
      setUpdateInfo({
        ...info,
        download_url: decision.releaseUrl,
      });
      setUpdateState('notify_only');
      setTimeout(() => setIsVisible(true), 100);
    } catch (error) {
      const errorMsg = error instanceof Error ? error.message : String(error);
      console.warn('[ModGuard] Upstream update check failed:', errorMsg);
      if (!isManual) {
        onClose();
        return;
      }
      setUpdateState('error');
      setTimeout(() => setIsVisible(true), 100);
      showToast(`${t('settings.about.update_check_failed', '检查更新失败')}: ${errorMsg}`, 'error');
    }
  };

  const handleOpenUpstreamRelease = async () => {
    const url = resolveUpstreamReleaseUrl(updateInfo?.download_url);
    try {
      const { openUrl } = await import('@tauri-apps/plugin-opener');
      await openUrl(url);
    } catch {
      window.open(url, '_blank', 'noopener,noreferrer');
    }
  };

  const handleClose = () => {
    setIsClosing(true);
    setIsVisible(false);
    setTimeout(onClose, 300);
  };

  if (updateState === 'none' || updateState === 'checking') {
    return null;
  }

  return (
    <div
      className={`
        fixed top-6 right-6 z-[200]
        transition-all duration-500 ease-[cubic-bezier(0.34,1.56,0.64,1)]
        ${isVisible && !isClosing ? 'translate-y-0 opacity-100 scale-100' : '-translate-y-4 opacity-0 scale-95'}
      `}
    >
      <div className="
        relative overflow-hidden
        w-96 max-w-[calc(100vw-3rem)] p-5
        rounded-2xl
        border border-amber-300/40 dark:border-amber-500/30
        shadow-[0_8px_32px_0_rgba(0,0,0,0.3)]
        backdrop-blur-xl
        bg-white/90 dark:bg-base-100/95
        group
      ">
        <div className="absolute -top-10 -right-10 w-32 h-32 bg-amber-500/15 rounded-full blur-3xl pointer-events-none" />
        <div className="absolute -bottom-10 -left-10 w-32 h-32 bg-blue-500/15 rounded-full blur-3xl pointer-events-none" />

        <div className="relative z-10">
          <div className="flex items-start justify-between mb-3">
            <div className="flex items-center gap-2.5">
              <div className="p-1.5 rounded-lg bg-gradient-to-br from-amber-500 to-orange-600 shadow-sm">
                <ShieldCheck className="w-4 h-4 text-white" />
              </div>
              <div>
                <div className="flex items-center gap-1.5 flex-wrap">
                  <h3 className="font-bold text-gray-900 dark:text-white leading-tight text-sm">
                    {updateState === 'notify_only' ? '发现官方上游新版本' : '官方更新检测失败'}
                  </h3>
                  <span className="px-1.5 py-0.5 text-[10px] font-semibold rounded bg-amber-100 dark:bg-amber-900/40 text-amber-800 dark:text-amber-300 border border-amber-200 dark:border-amber-700/60">
                    {MOD_BUILD_BADGE}
                  </span>
                </div>
                {updateInfo && (
                  <div className="flex items-center gap-1.5 mt-1 font-mono text-xs">
                    <span className="text-gray-500 dark:text-gray-400">v{updateInfo.current_version}</span>
                    <span className="text-gray-400">→</span>
                    <span className="font-bold text-blue-600 dark:text-blue-400">v{updateInfo.latest_version}</span>
                    {updateInfo.channel === 'beta' && (
                      <span className="px-1.5 py-0.2 text-[10px] font-semibold rounded bg-amber-100 dark:bg-amber-900/40 text-amber-700 dark:text-amber-300 border border-amber-200 dark:border-amber-800">
                        Beta
                      </span>
                    )}
                  </div>
                )}
              </div>
            </div>

            <button
              onClick={handleClose}
              className="
                p-1 rounded-full
                text-gray-400 hover:text-gray-600 dark:text-gray-500 dark:hover:text-gray-300
                hover:bg-black/5 dark:hover:bg-white/10
                transition-all duration-200
              "
              aria-label={t('common.cancel', '关闭')}
            >
              <X className="w-4 h-4" />
            </button>
          </div>

          <div className="mb-4">
            <p className="text-xs text-gray-600 dark:text-gray-300 leading-relaxed">
              {updateState === 'notify_only'
                ? '已禁止官方安装包自动覆盖，避免丢失本地魔改补丁。请先查看官方更新日志，确认后拉取上游源码重新合入魔改并编译。'
                : '暂时无法连接官方上游检查新版本，请检查网络或代理设置后重试。'}
            </p>
          </div>

          {updateState === 'notify_only' && (
            <div className="flex gap-2">
              <button
                onClick={() => void handleOpenUpstreamRelease()}
                className="
                  flex-1
                  bg-gradient-to-r from-blue-600 to-indigo-600 hover:from-blue-500 hover:to-indigo-500
                  text-white text-xs font-semibold
                  py-2.5 px-3 rounded-xl
                  shadow-md shadow-blue-500/20
                  transition-all duration-200
                  flex items-center justify-center gap-1.5
                  active:scale-[0.98]
                "
              >
                <ExternalLink className="w-3.5 h-3.5" />
                <span>查看官方更新 (GitHub)</span>
              </button>
              <button
                onClick={handleClose}
                className="
                  px-3 py-2.5 rounded-xl
                  text-gray-500 hover:text-gray-700 dark:text-gray-400 dark:hover:text-gray-200
                  hover:bg-black/5 dark:hover:bg-white/10
                  transition-all duration-200
                  text-xs font-medium
                "
              >
                {t('update_notification.btn_later', '稍后提醒')}
              </button>
            </div>
          )}

          {updateState === 'error' && (
            <button
              onClick={() => {
                setUpdateState('checking');
                void checkUpstreamOnly(true);
              }}
              className="
                w-full
                bg-gradient-to-r from-blue-600 to-indigo-600 hover:from-blue-500 hover:to-indigo-500
                text-white text-xs font-semibold
                py-2.5 px-4 rounded-xl
                shadow-md shadow-blue-500/20
                transition-all duration-200
                flex items-center justify-center gap-2
                active:scale-[0.98]
              "
            >
              <RotateCcw className="w-3.5 h-3.5" />
              <span>{t('common.retry', '重试')}</span>
            </button>
          )}
        </div>
      </div>
    </div>
  );
};
