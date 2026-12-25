import { openUrl } from "@tauri-apps/plugin-opener";
import { relaunch } from "@tauri-apps/plugin-process";
import { check, type DownloadEvent, type Update } from "@tauri-apps/plugin-updater";
import { useEffect, useRef, useState } from "react";
import { app as appApi, gateway } from "./ipc/api";
import type { LatestReleaseInfo } from "./ipc/types";

type UpdateStage = "ready" | "downloading" | "installing" | "failed";

type DetectedUpdate =
  | { kind: "signed"; update: Update }
  | { kind: "release"; release: LatestReleaseInfo };

const RELEASES_LATEST_URL = "https://github.com/csmar432/aetherhub/releases/latest";
const RECHECK_INTERVAL_MS = 6 * 60 * 60 * 1000;
const FALLBACK_NOTES = "包含功能更新、稳定性改进与多平台兼容性修复。";

let inFlightCheck: Promise<DetectedUpdate | null> | null = null;

function detectedVersionOf(d: DetectedUpdate | null): string | null {
  if (!d) return null;
  return d.kind === "signed" ? d.update.version : d.release.version;
}

function checkForUpdate(): Promise<DetectedUpdate | null> {
  if (inFlightCheck) return inFlightCheck;
  const pending: Promise<DetectedUpdate | null> = (async (): Promise<DetectedUpdate | null> => {
    const proxy = await gateway
      .status()
      .then((s) => s.settings.proxyUrl?.trim() || undefined)
      .catch(() => undefined);
    const signed = await check({ timeout: 15_000, ...(proxy ? { proxy } : {}) }).catch(() => null);
    if (signed) return { kind: "signed", update: signed };
    const release = await appApi.checkLatestRelease().catch(() => null);
    if (release) return { kind: "release", release };
    return null;
  })().finally(() => {
    inFlightCheck = null;
  });
  inFlightCheck = pending;
  return pending;
}

export function UpdateNotice({ currentVersion }: { currentVersion?: string } = {}) {
  const [detected, setDetected] = useState<DetectedUpdate | null>(null);
  const [localVersion, setLocalVersion] = useState<string | undefined>(currentVersion);
  const [stage, setStage] = useState<UpdateStage>("ready");
  const [downloadedBytes, setDownloadedBytes] = useState(0);
  const [contentLength, setContentLength] = useState(0);
  const [failure, setFailure] = useState("");
  const [dismissedVersion, setDismissedVersion] = useState<string | null>(null);
  const stageRef = useRef<UpdateStage>(stage);
  stageRef.current = stage;

  useEffect(() => {
    if (currentVersion) setLocalVersion(currentVersion);
  }, [currentVersion]);

  useEffect(() => {
    if (localVersion) return;
    let active = true;
    void appApi
      .status()
      .then((s) => {
        if (active && s.version) setLocalVersion(s.version);
      })
      .catch(() => {});
    return () => {
      active = false;
    };
  }, [localVersion]);

  const detectedVersionRef = useRef<string | null>(null);

  useEffect(() => {
    if (import.meta.env.DEV) return;
    let active = true;
    const runCheck = () => {
      void checkForUpdate().then((next) => {
        if (!active || !next) return;
        if (stageRef.current === "downloading" || stageRef.current === "installing") return;
        const nextVer = detectedVersionOf(next);
        if (detectedVersionRef.current !== nextVer) {
          detectedVersionRef.current = nextVer;
          setStage("ready");
          setFailure("");
        }
        setDetected(next);
      });
    };
    const timer = window.setTimeout(runCheck, 2_500);
    const interval = window.setInterval(runCheck, RECHECK_INTERVAL_MS);
    return () => {
      active = false;
      window.clearTimeout(timer);
      window.clearInterval(interval);
    };
  }, []);

  const nextVersion = detectedVersionOf(detected);
  if (!detected || (nextVersion && dismissedVersion === nextVersion)) return null;

  const fromVersion =
    localVersion ?? (detected.kind === "signed" ? detected.update.currentVersion : undefined);
  const versionBadge = fromVersion ? `v${fromVersion} → v${nextVersion}` : `v${nextVersion}`;

  if (detected.kind === "release") {
    const { release } = detected;
    return (
      <section className="update-notice" aria-live="polite" aria-label="AetherHub 更新">
        <div className="update-mark" aria-hidden>
          ↓
        </div>
        <div className="update-copy">
          <div className="update-title-row">
            <strong>发现新版本</strong>
            <span className="tag mono">{versionBadge}</span>
            <span className="tag">GitHub Release</span>
          </div>
          <p>{release.notes?.trim() || FALLBACK_NOTES}</p>
        </div>
        <div className="update-actions">
          <button
            type="button"
            className="btn btn-sm btn-primary"
            onClick={() => void openUrl(release.url)}
          >
            前往下载
          </button>
          <button
            type="button"
            className="btn btn-sm btn-quiet"
            onClick={() => setDismissedVersion(release.version)}
          >
            稍后
          </button>
        </div>
      </section>
    );
  }

  const update = detected.update;

  const progress =
    contentLength > 0
      ? Math.min(100, Math.round((downloadedBytes / contentLength) * 100))
      : null;

  async function installUpdate() {
    const availableUpdate = update;
    setFailure("");
    setDownloadedBytes(0);
    setContentLength(0);
    setStage("downloading");

    try {
      await availableUpdate.downloadAndInstall((event: DownloadEvent) => {
        if (event.event === "Started") {
          setContentLength(event.data.contentLength ?? 0);
          return;
        }
        if (event.event === "Progress") {
          setDownloadedBytes((current) => current + event.data.chunkLength);
          return;
        }
        setStage("installing");
      });
      await relaunch();
    } catch (error) {
      setFailure(error instanceof Error ? error.message : "更新失败，请稍后重试。");
      setStage("failed");
    }
  }

  return (
    <section className="update-notice" aria-live="polite" aria-label="AetherHub 更新">
      <div className="update-mark" aria-hidden>
        ↓
      </div>
      <div className="update-copy">
        <div className="update-title-row">
          <strong>发现新版本</strong>
          <span className="tag mono">{versionBadge}</span>
          <span className="tag tag-ok">来源已校验</span>
        </div>
        {stage === "ready" ? (
          <p>{update.body?.trim() || FALLBACK_NOTES}</p>
        ) : null}
        {stage === "downloading" ? (
          <div>
            <p>{progress === null ? "正在下载安装包…" : `正在下载… ${progress}%`}</p>
            <div className="update-progress" aria-hidden>
              <span style={{ width: `${progress ?? 12}%` }} />
            </div>
          </div>
        ) : null}
        {stage === "installing" ? <p>下载完成，正在安装并重新启动…</p> : null}
        {stage === "failed" ? <p className="update-error">{failure}</p> : null}
      </div>
      <div className="update-actions">
        {stage === "ready" || stage === "failed" ? (
          <button type="button" className="btn btn-sm btn-primary" onClick={() => void installUpdate()}>
            {stage === "failed" ? "重试" : "立即更新"}
          </button>
        ) : null}
        {stage === "failed" ? (
          <button
            type="button"
            className="btn btn-sm"
            onClick={() => void openUrl(RELEASES_LATEST_URL)}
          >
            前往 GitHub 下载
          </button>
        ) : null}
        {stage !== "installing" ? (
          <button
            type="button"
            className="btn btn-sm btn-quiet"
            disabled={stage === "downloading"}
            onClick={() => setDismissedVersion(update.version)}
          >
            稍后
          </button>
        ) : null}
      </div>
    </section>
  );
}
