import { useEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { AnimatePresence, motion } from 'framer-motion';
import { LoaderCircle } from 'lucide-react';
import { useResourcePackStore } from '../store/useResourcePackStore';
import { formatDownloadSpeed, formatMegabytes, formatRemainingTime } from '../lib/utils';
import Tooltip from './Tooltip';
import ResonanceIcon from './ResonanceModeIcon';

/** 下载完成后保留"已更新"提示的时长，够看清但不占位太久。 */
const DONE_VISIBLE_MS = 4000;

const PHASE_LABEL: Record<string, string> = {
  manifest: '检查资源包',
  delta: '增量更新',
  archive: '完整下载',
};

/**
 * 资源包后台下载的全局指示器。
 *
 * 资源包在启动后自动更新，但下载可能持续几分钟，而界面只有设置页会显示它。
 * 这段空窗期里新角色没有头像，很容易被误判成资源包发版出了问题。这里用一个
 * 左下角的小胶囊在任何页面提示进度：不打断操作、不抢焦点，完成后短暂显示
 * "已更新"即消失。
 */
export default function ResourcePackIndicator() {
  const status = useResourcePackStore((state) => state.status);
  const [doneVisible, setDoneVisible] = useState(false);
  const wasInProgress = useRef(false);

  useEffect(() => {
    const inProgress = status?.in_progress === true;
    if (wasInProgress.current && !inProgress) {
      setDoneVisible(true);
      const timer = window.setTimeout(() => setDoneVisible(false), DONE_VISIBLE_MS);
      wasInProgress.current = inProgress;
      return () => window.clearTimeout(timer);
    }
    wasInProgress.current = inProgress;
    if (inProgress) setDoneVisible(false);
    return undefined;
  }, [status?.in_progress]);

  if (typeof document === 'undefined') return null;
  const downloading = status?.in_progress === true;
  const visible = downloading || doneVisible;
  const percent = downloading && status?.total
    ? Math.min(100, Math.floor(status.downloaded / status.total * 100))
    : null;
  const speed = status?.speed_bps ?? null;
  const eta = status?.total && speed && status.downloaded > 0
    ? Math.max(0, (status.total - status.downloaded) / speed)
    : null;

  const label = downloading
    ? PHASE_LABEL[status?.phase ?? ''] ?? '资源包更新'
    : '资源包已更新';

  const detail = doneVisible && !downloading
    ? `资源包 v${status?.version ?? ''} 已安装，缺少头像的角色现在可以正常显示`
    : [
        status?.mode === 'delta' ? '本次为增量更新' : status?.mode === 'archive' ? '本次需要完整下载' : null,
        status?.planned_total ? `约 ${formatMegabytes(status.planned_total)}` : null,
        speed ? formatDownloadSpeed(speed) : null,
        eta === null ? null : `剩余约 ${formatRemainingTime(eta)}`,
        status?.proxy ?? null,
      ].filter(Boolean).join(' · ') || '正在检查资源包清单';

  return createPortal(
    <div className="pointer-events-none fixed bottom-9 left-6 z-30">
      <AnimatePresence initial={false}>
        {visible && (
          <motion.div
            initial={{ opacity: 0, y: 8 }}
            animate={{ opacity: 1, y: 0 }}
            exit={{ opacity: 0, y: 8 }}
            transition={{ duration: 0.2, ease: [0.16, 1, 0.3, 1] }}
          >
            <Tooltip content={detail} className="pointer-events-auto" contentClassName="whitespace-normal max-w-[240px]">
              <div
                role="status"
                aria-live="polite"
                className="flex items-center gap-2 rounded-full border border-white/[0.10] bg-[#0b1417]/[0.92] px-2.5 py-1 text-[10px] text-wave shadow-[0_6px_18px_rgba(0,0,0,0.32)] backdrop-blur"
              >
                {downloading ? (
                  <LoaderCircle size={12} className="shrink-0 animate-spin text-[#8fc8be]" />
                ) : (
                  <ResonanceIcon kind="success" size={12} className="shrink-0 text-[#8fc8be]" />
                )}
                <span className="shrink-0 tabular-nums text-tide-dim">{label}</span>
                {downloading && (
                  <>
                    <span className="h-3 w-px bg-white/10" />
                    <span className="w-[26px] shrink-0 text-right tabular-nums text-wave">
                      {percent === null ? '…' : `${percent}%`}
                    </span>
                    <span className="h-1 w-14 shrink-0 overflow-hidden rounded-full bg-white/[0.10]">
                      <span
                        className="block h-full rounded-full bg-[#8fc8be] transition-[width] duration-200"
                        style={{ width: percent === null ? '12%' : `${percent}%` }}
                      />
                    </span>
                  </>
                )}
              </div>
            </Tooltip>
          </motion.div>
        )}
      </AnimatePresence>
    </div>,
    document.body,
  );
}
