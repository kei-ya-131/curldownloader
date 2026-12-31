(function (root, factory) {
  if (typeof module === 'object' && module.exports) {
    module.exports = (browserApi, options = {}) => factory(
      browserApi,
      require('./core.js'),
      require('./storage.js'),
      require('./status.js'),
      require('./native-session.js'),
      require('./request-context.js'),
      options
    );
  } else {
    root.CurlDownloaderBackground = factory(
      root.browser,
      root.CurlExtensionCore,
      root.CurlExtensionStorage,
      root.CurlExtensionStatus,
      root.CurlDownloaderNativeSession,
      root.CurlExtensionRequestContext,
      {}
    );
  }
})(typeof globalThis === 'object' ? globalThis : this, function (browserApi, core, storage, status, nativeSessionFactory, requestContextFactory, runtimeOptions) {
  'use strict';
  runtimeOptions = runtimeOptions || {};
  status = status || {};
  const now = typeof runtimeOptions.now === 'function' ? runtimeOptions.now : Date.now;
  const requestTracker = runtimeOptions.requestTracker || (
    requestContextFactory && typeof requestContextFactory.createRequestContextTracker === 'function'
      ? requestContextFactory.createRequestContextTracker({ now })
      : null
  );
  const nativeSession = runtimeOptions.nativeSession || (
    typeof nativeSessionFactory === 'function'
      ? nativeSessionFactory(browserApi, { idleMs: runtimeOptions.nativeIdleMs })
      : null
  );

  function startupFields(autoStart, startIntentUnixMs) {
    if (!autoStart) return { auto_start: false };
    const intent = Number(startIntentUnixMs);
    return {
      auto_start: true,
      start_intent_unix_ms: Number.isFinite(intent) ? intent : now()
    };
  }

  function passiveStartupFields() {
    return { auto_start: true };
  }

  const pendingDownloads = new Map();
  let nextPageDownloadId = -1;
  const settingsTabs = new Map();
  const reauthorizationInFlight = new Map();
  const taskBindings = new Map();
  const managedFallbackIds = new Set();
  const managedFallbackUrls = new Map();
  const nativeRetryOptions = {
    attempts: Number.isInteger(runtimeOptions.attempts) ? Math.max(1, runtimeOptions.attempts) : 5,
    delayMs: Number.isFinite(runtimeOptions.delayMs) ? Math.max(0, runtimeOptions.delayMs) : 2000
  };
  const badgeRefreshIntervalMs = Number.isFinite(runtimeOptions.badgeRefreshIntervalMs)
    ? Math.max(50, runtimeOptions.badgeRefreshIntervalMs)
    : 500;
  const badgeTimersEnabled = runtimeOptions.timers !== false;
  const browserActionApi = browserApi && (browserApi.browserAction || browserApi.action);
  let badgeSyncTimer = null;
  let badgeRefreshInFlight = false;
  let badgeSyncRunning = false;
  let lastBadgeSummary = null;
  let lastTaskList = [];
  let restartDelayMs = 500;
  let restartCooldownUntil = 0;
  let popupOpen = false;

  function defaultProxy() {
    return { enabled: false, protocol: 'http', host: '', port: 8080, username: '' };
  }

  function sameOrigin(left, right) {
    try {
      const a = new URL(String(left));
      const b = new URL(String(right));
      return a.protocol === b.protocol
        && a.hostname.toLowerCase() === b.hostname.toLowerCase()
        && (a.port || (a.protocol === 'https:' ? '443' : '80'))
          === (b.port || (b.protocol === 'https:' ? '443' : '80'));
    } catch (_error) {
      return false;
    }
  }

  async function requestContextForEnqueue(pending) {
    const context = pending.requestContext;
    if (!context) return null;
    const headers = Array.isArray(context.headers)
      ? context.headers.map((header) => ({ name: header.name, value: header.value }))
      : [];
    const capturedOriginMatches = sameOrigin(context.headersUrl || context.finalUrl, pending.url);
    const safeRedirectHeaders = new Set(['accept', 'accept-language', 'referer', 'user-agent']);
    const filteredHeaders = capturedOriginMatches
      ? headers
      : headers.filter((header) => safeRedirectHeaders.has(String(header.name || '').toLowerCase()));
    const cookiesApi = browserApi && browserApi.cookies;
    const cookieStoreId = context.cookieStoreId || pending.cookieStoreId;
    if (cookiesApi && typeof cookiesApi.getAll === 'function' && cookieStoreId) {
      try {
        if (!core.isSupportedDownloadUrl(pending.url)) return { ...context, headers: filteredHeaders };
        const cookies = await cookiesApi.getAll({
          url: pending.url,
          storeId: String(cookieStoreId),
          firstPartyDomain: ''
        });
        const cookiePairs = (Array.isArray(cookies) ? cookies : [])
          .filter((cookie) => cookie
            && cookie.storeId === String(cookieStoreId)
            && cookie.firstPartyDomain === ''
            && !cookie.partitionKey
            && /^[!#$%&'*+.^_`|~0-9A-Za-z-]+$/.test(String(cookie.name || ''))
            && !/[;\r\n\0]/.test(String(cookie.value === undefined ? '' : cookie.value)))
          .map((cookie) => `${String(cookie.name)}=${String(cookie.value || '')}`);
        const hasCapturedCookie = filteredHeaders.some(
          (header) => String(header.name || '').toLowerCase() === 'cookie'
        );
        if (cookiePairs.length > 0 && !hasCapturedCookie) {
          const originalCookieIndex = filteredHeaders.findIndex(
            (header) => String(header.name || '').toLowerCase() === 'cookie'
          );
          const withoutCookie = filteredHeaders.filter(
            (header) => String(header.name || '').toLowerCase() !== 'cookie'
          );
          const cookieHeader = { name: 'Cookie', value: cookiePairs.join('; ') };
          const insertAt = originalCookieIndex < 0
            ? withoutCookie.length
            : Math.min(originalCookieIndex, withoutCookie.length);
          withoutCookie.splice(insertAt, 0, cookieHeader);
          return { ...context, headers: withoutCookie };
        }
      } catch (_error) {
        // Keep the captured request context when this exact store query fails.
      }
    }
    return { ...context, headers: filteredHeaders };
  }

  function clonePending(pending) {
    return {
      downloadId: pending.downloadId,
      url: pending.url,
      filename: pending.filename,
      targetDir: pending.targetDir || '',
      externalSupported: pending.externalSupported !== false,
      forceRecreate: Boolean(pending.forceRecreate),
      firefoxDownloadRemoved: Boolean(pending.firefoxDownloadRemoved),
      proxy: {
        enabled: Boolean(pending.proxy && pending.proxy.enabled),
        protocol: (pending.proxy && pending.proxy.protocol) || 'http',
        host: (pending.proxy && pending.proxy.host) || '',
        port: Number((pending.proxy && pending.proxy.port) || 8080),
        username: (pending.proxy && pending.proxy.username) || ''
      }
    };
  }

  function pathIsAbsolute(path) {
    return /^[A-Za-z]:[\\/]/.test(path) || /^\\\\/.test(path);
  }

  function validateForm(form) {
    if (!form || typeof form !== 'object') return '下載設定無效';
    if (!String(form.filename || '').trim()) return '下載名稱不可為空';
    if (!pathIsAbsolute(String(form.targetDir || '').trim())) return '下載目錄必須是 Windows 絕對路徑';
    const segments = form.segments === undefined ? 4 : Number(form.segments);
    if (!['smart', 'fixed', 'capped', 'single'].includes(form.downloadMode ?? 'smart')) return '下載模式無效';
    if (!Number.isInteger(segments)) return '並行下載數必須是整數';
    if (segments < 1 || segments > 65535) return '並行下載數必須介乎 1 至 65535';
    const proxy = form.proxy || {};
    if (!proxy.enabled) return null;
    if (!['http', 'https', 'socks5', 'socks5h'].includes(String(proxy.protocol))) {
      return 'Proxy 類型無效';
    }
    if (!String(proxy.host || '').trim()) return 'Proxy 主機不可為空';
    const port = Number(proxy.port);
    if (!Number.isInteger(port) || port < 1 || port > 65535) return 'Proxy 連接埠無效';
    return null;
  }

  function notifyFailure(message) {
    if (!browserApi.notifications || !browserApi.notifications.create) return Promise.resolve();
    return browserApi.notifications.create({
      type: 'basic',
      title: 'Curl Downloader',
      message: message || 'Native host 未能接收下載，已恢復 Firefox。'
    }).catch(() => undefined);
  }

  function sendNative(message) {
    if (!nativeSession) throw new Error('Firefox 不支援持續 Native Messaging');
    return nativeSession.send(message);
  }
  async function sendNativeWithRetry(message, options = nativeRetryOptions) {
    const attempts = Number.isInteger(options.attempts)
      ? Math.max(1, options.attempts)
      : nativeRetryOptions.attempts;
    const delayMs = Number.isFinite(options.delayMs)
      ? Math.max(0, options.delayMs)
      : nativeRetryOptions.delayMs;
    let lastError;
    for (let attempt = 0; attempt < attempts; attempt += 1) {
      try {
        return await sendNative(message);
      } catch (error) {
        lastError = error;
        if (attempt + 1 < attempts && delayMs > 0) {
          await new Promise((resolve) => setTimeout(resolve, delayMs));
        }
      }
    }
    throw lastError || new Error('Native host unavailable');
  }

  function callBrowserAction(method, details) {
    if (!browserActionApi || typeof browserActionApi[method] !== 'function') return;
    try {
      const result = browserActionApi[method](details);
      if (result && typeof result.catch === 'function') result.catch(() => undefined);
    } catch (_error) {
      // BrowserAction updates are best effort and must not interrupt downloads.
    }
  }

  function clearBadgeTimer() {
    if (badgeSyncTimer !== null) clearTimeout(badgeSyncTimer);
    badgeSyncTimer = null;
  }

  function updateNativeKeepAlive(hasActive = Boolean(lastBadgeSummary && lastBadgeSummary.hasActive)) {
    if (nativeSession && typeof nativeSession.setKeepAlive === 'function') {
      nativeSession.setKeepAlive(popupOpen || Boolean(hasActive));
    }
  }
  function scheduleBadgeRefresh(delayMs = badgeRefreshIntervalMs) {
    clearBadgeTimer();
    if (!badgeTimersEnabled || !badgeSyncRunning) return;
    badgeSyncTimer = setTimeout(() => {
      badgeSyncTimer = null;
      void refreshTaskStatus();
    }, Math.max(0, delayMs));
    if (typeof badgeSyncTimer.unref === 'function') badgeSyncTimer.unref();
  }

  function applyBadge(summary, warning = false) {
    if (!status.badgeState) return;
    const state = status.badgeState(summary);
    const color = warning ? '#d946ef' : state.color;
    const title = warning
      ? `${state.title}，正在重新連線`
      : state.title;
    callBrowserAction('setBadgeText', { text: state.text });
    callBrowserAction('setBadgeBackgroundColor', { color });
    callBrowserAction('setTitle', { title });
    if (status.iconDetails) {
      callBrowserAction('setIcon', status.iconDetails(state.progressStep));
    }
  }

  function applyTaskSummary(tasks) {
    const normalizedTasks = Array.isArray(tasks) ? tasks : [];
    const summary = status.summarizeTasks(normalizedTasks);
    lastTaskList = normalizedTasks;
    lastBadgeSummary = summary;
    restartCooldownUntil = 0;
    if (summary.hasActive) {
      badgeSyncRunning = true;
      restartDelayMs = 500;
      applyBadge(summary);
      scheduleBadgeRefresh();
    } else {
      badgeSyncRunning = false;
      clearBadgeTimer();
      restartDelayMs = 500;
      applyBadge(summary);
    }
    updateNativeKeepAlive(summary.hasActive);
    return summary;
  }

  async function refreshTaskStatus(options = {}) {
    const fromPopup = Boolean(options.fromPopup);
    const startIntentUnixMs = Number(options.startIntentUnixMs);
    const hasExplicitStartIntent = Number.isFinite(startIntentUnixMs) && startIntentUnixMs > 0;
    if (fromPopup && !hasExplicitStartIntent && restartCooldownUntil > now()) {
      return lastBadgeSummary
        ? { ok: true, tasks: lastTaskList, stale: true }
        : nativeUnavailable('Curl Downloader 正在重試連線，請稍候。');
    }
    if (badgeRefreshInFlight) return { ok: true, tasks: lastTaskList };
    badgeRefreshInFlight = true;
    let failedResponse = null;
    try {
      const response = await listTasks({ startIntentUnixMs });
      if (!response || !response.ok) {
        failedResponse = response;
        throw new Error(response && response.error || '無法讀取 Curl Downloader 任務。');
      }
      applyTaskSummary(response.tasks);
      return response;
    } catch (_error) {
      if (failedResponse && failedResponse.code === 'manually_stopped') {
        badgeSyncRunning = false;
        clearBadgeTimer();
        applyBadge({ activeCount: 0, hasFailure: false, hasProxyPassword: false });
        updateNativeKeepAlive(false);
        if (nativeSession && typeof nativeSession.close === 'function') {
          nativeSession.close('Curl Downloader manually stopped');
        }
        return failedResponse;
      }
      const retryDelay = restartDelayMs;
      restartCooldownUntil = now() + retryDelay;
      if (lastBadgeSummary && lastBadgeSummary.hasActive) {
        badgeSyncRunning = true;
        applyBadge(lastBadgeSummary, true);
        scheduleBadgeRefresh(retryDelay);
        restartDelayMs = Math.min(30000, restartDelayMs * 2);
      } else {
        badgeSyncRunning = false;
        clearBadgeTimer();
        applyBadge({ activeCount: 0, hasFailure: false, hasProxyPassword: false });
        restartDelayMs = Math.min(30000, restartDelayMs * 2);
      }
      return failedResponse || nativeUnavailable('Curl Downloader 未啟動或尚未註冊 Native host，無法讀取任務。');
    } finally {
      badgeRefreshInFlight = false;
    }
  }
  function nativeUnavailable(error) {
    return {
      ok: false,
      code: 'native_unavailable',
      error: error || 'Curl Downloader 未啟動或尚未註冊 Native host。'
    };
  }

  function consumeManagedFallback(download) {
    if (managedFallbackIds.delete(download.id)) return true;
    const count = managedFallbackUrls.get(download.url) || 0;
    if (count > 0) {
      if (count === 1) managedFallbackUrls.delete(download.url);
      else managedFallbackUrls.set(download.url, count - 1);
      return true;
    }
    return false;
  }

  function markManagedFallbackUrl(url) {
    managedFallbackUrls.set(url, (managedFallbackUrls.get(url) || 0) + 1);
  }

  function unmarkManagedFallbackUrl(url) {
    const count = managedFallbackUrls.get(url) || 0;
    if (count <= 1) managedFallbackUrls.delete(url);
    else managedFallbackUrls.set(url, count - 1);
  }

  async function restoreFirefoxDownload(pending) {
    if (pending.pageDownload) return sendPageDownloadAction(pending, 'restore-page-download');
    if (pending.firefoxDownloadRemoved === false && pending.forceRecreate) {
      const removed = await cancelAndEraseDownload(pending);
      if (!removed) {
        pending.forceRecreate = false;
      }
    }
    if (!pending.forceRecreate) {
      try {
        await browserApi.downloads.resume(pending.downloadId);
        return { ok: true, recreated: false };
      } catch (_error) {
        // The item may have disappeared or Firefox may reject resume after a pause failure.
        if (pending.firefoxDownloadRemoved === false) {
          return { ok: false, recreated: false };
        }
      }
    }

    markManagedFallbackUrl(pending.url);
    try {
      const id = await browserApi.downloads.download({
        url: pending.url,
        filename: core.fallbackFilename(pending.filename),
        saveAs: false,
        conflictAction: 'uniquify'
      });
      if (managedFallbackUrls.get(pending.url)) managedFallbackIds.add(id);
      return { ok: true, recreated: true, id };
    } catch (_error) {
      unmarkManagedFallbackUrl(pending.url);
      return { ok: false, recreated: false };
    }
  }

  async function restorePendingAfterTabClose(pending) {
    if (pending.operation) {
      pending.closeRequested = true;
      return {
        ok: false,
        deferred: true,
        error: '此下載仍在處理中；請稍後重新開啟設定頁。'
      };
    }
    if (pending.acceptanceUnknown) {
      pending.operation = 'reopen-settings';
      try {
        await openRetrySettingsTab(pending.downloadId);
        return {
          ok: false,
          deferred: true,
          error: 'Curl Downloader 任務狀態尚未確認；已重新開啟設定頁，請按「提交」重試。'
        };
      } finally {
        if (pendingDownloads.get(pending.downloadId) === pending) {
          pending.operation = null;
        }
      }
    }
    pending.operation = 'restore-on-close';
    try {
      if (pending.acceptedTaskId !== undefined) {
        const cancelled = await cancelPendingCurlTask(pending);
        if (!cancelled) {
          await notifyFailure('Curl Downloader 任務尚未取消；為避免重複下載，請重新開啟設定頁重試。');
          await openRetrySettingsTab(pending.downloadId);
          return { ok: false, error: 'Curl Downloader 任務尚未取消。' };
        }
      }
      return await restoreFirefoxDownload(pending);
    } finally {
      if (pendingDownloads.get(pending.downloadId) === pending) {
        pending.operation = null;
      }
    }
  }

  async function processCloseRequest(pending) {
    if (pendingDownloads.get(pending.downloadId) !== pending
        || !pending.closeRequested
        || pending.operation) {
      return null;
    }
    pending.closeRequested = false;
    const result = await restorePendingAfterTabClose(pending);
    if (result.ok) {
      pendingDownloads.delete(pending.downloadId);
    } else {
      await notifyFailure(result.error || 'Firefox 下載未能恢復；請重新開啟設定頁後重試。');
    }
    return result;
  }

  async function restoreAfterInterceptionFailure(pending) {
    if (pending.firefoxDownloadRemoved) {
      pending.forceRecreate = true;
      return restoreFirefoxDownload(pending);
    }
    const removed = await cancelAndEraseDownload(pending);
    if (removed) {
      pending.forceRecreate = true;
      return restoreFirefoxDownload(pending);
    }
    pending.forceRecreate = false;
    return restoreFirefoxDownload(pending);
  }

  // Firefox displays its native download panel as soon as onCreated fires.
  // Remove the original item immediately; a Firefox fallback is recreated
  // only when the user explicitly chooses it.
  async function cancelAndEraseDownload(pending) {
    let cancelled = true;
    try {
      await browserApi.downloads.cancel(pending.downloadId);
    } catch (_error) {
      cancelled = false;
    }
    if (!cancelled) return false;
    for (let attempt = 0; attempt < 3; attempt += 1) {
      try {
        await browserApi.downloads.erase({ id: pending.downloadId });
        pending.firefoxDownloadRemoved = true;
        return true;
      } catch (_error) {
        // Firefox can finish cancelling the item just after cancel() resolves.
        // A few immediate retries avoid reopening the native download panel.
        if (attempt < 2) await Promise.resolve();
      }
    }
    return false;
  }

  async function cancelFirefoxDownload(pending) {
    if (pending.pageDownload) {
      const result = await sendPageDownloadAction(pending, 'release-page-download');
      if (result.ok) pendingDownloads.delete(pending.downloadId);
      return result;
    }
    if (pending.firefoxDownloadRemoved) {
      pendingDownloads.delete(pending.downloadId);
      return { ok: true };
    }
    try {
      await browserApi.downloads.cancel(pending.downloadId);
    } catch (_error) {
      return { ok: false, error: 'Firefox 下載未能取消。' };
    }
    try {
      await browserApi.downloads.erase({ id: pending.downloadId });
    } catch (_error) {
      return { ok: false, error: 'Firefox 下載已取消，但未能隱藏下載項目。' };
    }
    return { ok: true };
  }

  async function restoreAndReport(pending) {
    const result = await restoreFirefoxDownload(pending);
    if (!result.ok) {
      return {
        ok: false,
        error: 'Firefox 下載未能恢復；請保留此設定頁並稍後重試。'
      };
    }
    return result;
  }

  async function cancelAcceptedTask(taskId) {
    if (taskId === undefined || taskId === null) return false;
    try {
      const response = await sendNativeWithRetry({
        type: 'cancel_task',
        task_id: Number(taskId),
        ...passiveStartupFields()
      });
      return Boolean(response && response.type === 'action_result' && response.ok);
    } catch (_error) {
      return false;
    }
  }

  async function cancelAcceptedOrKeepPending(pending, taskId) {
    const cancelled = await cancelAcceptedTask(taskId);
    pending.acceptedTaskId = taskId;
    pending.acceptedTaskCancelled = cancelled;
    return cancelled;
  }

  async function cancelPendingCurlTask(pending) {
    if (pending.acceptedTaskId === undefined || pending.acceptedTaskCancelled) return true;
    return cancelAcceptedTask(pending.acceptedTaskId);
  }

  async function openSettingsTab(downloadId) {
    const getUrl = browserApi.runtime.getURL
      ? browserApi.runtime.getURL('settings.html')
      : 'settings.html';
    const tab = await browserApi.tabs.create({
      url: `${getUrl}?downloadId=${encodeURIComponent(downloadId)}`
    });
    if (tab && tab.id !== undefined) settingsTabs.set(tab.id, downloadId);
    return tab;
  }

  async function openRetrySettingsTab(downloadId) {
    try {
      return await openSettingsTab(downloadId);
    } catch (_error) {
      await notifyFailure('Firefox 下載仍待處理；請從擴充功能重新開啟下載設定頁。');
      return null;
    }
  }

  function nativeErrorCode(error) {
    const code = error && error.code;
    return typeof code === 'string' && /^[A-Za-z0-9_]{1,64}$/.test(code) ? code : null;
  }

  async function focusFirefoxSource(binding) {
    if (!binding) return null;
    const matchesContainer = (tab) => {
      if (!tab) return false;
      if (Boolean(tab.incognito) !== Boolean(binding.incognito)) return false;
      if (binding.cookieStoreId && tab.cookieStoreId && tab.cookieStoreId !== binding.cookieStoreId) {
        return false;
      }
      return true;
    };
    if (Number.isInteger(binding.tabId) && browserApi.tabs && browserApi.tabs.get) {
      try {
        const tab = await browserApi.tabs.get(binding.tabId);
        if (matchesContainer(tab)) {
          if (browserApi.tabs.update) await browserApi.tabs.update(tab.id, { active: true });
          return tab;
        }
        binding.tabId = null;
      } catch (_error) {
        // The original tab may have been closed; look for another tab below.
        binding.tabId = null;
      }
    }
    if (browserApi.tabs && browserApi.tabs.query && binding.sourceOrigin) {
      try {
        const tabs = await browserApi.tabs.query({ url: [`${binding.sourceOrigin}/*`] });
        const tab = (Array.isArray(tabs) ? tabs : []).find(matchesContainer);
        if (tab) {
          if (browserApi.tabs.update) await browserApi.tabs.update(tab.id, { active: true });
          return tab;
        }
      } catch (_error) {
        // Query permissions vary across Firefox versions.
      }
    }
    if (binding.incognito || !browserApi.tabs || !browserApi.tabs.create || !binding.sourcePageUrl) {
      return null;
    }
    try {
      const tab = await browserApi.tabs.create({ url: binding.sourcePageUrl, active: true });
      if (tab && tab.id !== undefined) {
        binding.tabId = tab.id;
        taskBindings.set(binding.taskId, binding);
      }
      return tab || null;
    } catch (_error) {
      return null;
    }
  }

  async function waitForFirefoxReauthorization(taskId, binding, sessionId) {
    const deadline = now() + 5 * 60 * 1000;
    try {
      while (now() < deadline) {
        const requestContext = requestTracker && requestTracker.claimReauthorization
          ? requestTracker.claimReauthorization(sessionId)
          : null;
        if (requestContext) {
          const refreshedContext = await requestContextForEnqueue({
            url: requestContext.finalUrl,
            cookieStoreId: requestContext.cookieStoreId,
            requestContext
          });
          const wireContext = core.serializeRequestContext(refreshedContext, {
            url: requestContext.finalUrl,
            referrer: requestContext.sourcePageUrl
          });
          try {
            const response = await sendNativeWithRetry({
              type: 'refresh_firefox_authorization',
              task_id: Number(taskId),
              request_context: wireContext,
              ...startupFields(true, now())
            });
            if (!response || response.type !== 'action_result' || !response.ok) {
              const error = response && response.error && response.error.message
                ? response.error.message
                : 'Curl Downloader 未能套用 Firefox 重新授權。';
              await notifyFailure(error);
              return { ok: false, error };
            }
            await rememberTaskBinding(taskId, requestContext);
            void refreshTaskStatus();
            await notifyFailure('Firefox 重新授權成功，已恢復原任務下載。');
            return { ok: true };
          } catch (_error) {
            const error = 'Native host 未能接收 Firefox 重新授權，請稍後重試。';
            await notifyFailure(error);
            return { ok: false, error };
          }
        }
        await new Promise((resolve) => setTimeout(resolve, 250));
      }
      const error = '等待 Firefox 重新授權已逾時（5 分鐘）；請重新按「重新授權」。';
      await notifyFailure(error);
      return { ok: false, error };
    } finally {
      if (requestTracker && requestTracker.cancelReauthorization) {
        requestTracker.cancelReauthorization(sessionId);
      }
      reauthorizationInFlight.delete(Number(taskId));
    }
  }

  async function startFirefoxReauthorization(taskId) {
    const normalizedId = validTaskId(taskId);
    if (normalizedId === null) return { ok: false, error: '任務編號無效。' };
    if (reauthorizationInFlight.has(normalizedId)) {
      return { ok: true, waiting: true, message: '已在等待 Firefox 重新授權，請在來源頁按一次下載。' };
    }
    if (!requestTracker || typeof requestTracker.beginReauthorization !== 'function') {
      return { ok: false, error: '目前 Firefox 版本不支援重新授權追蹤。' };
    }
    const binding = await loadTaskBinding(normalizedId);
    if (!binding) {
      return { ok: false, error: '找不到原來源分頁；請先在 Firefox 開啟原下載頁，再重試。' };
    }
    binding.taskId = normalizedId;
    const tab = await focusFirefoxSource(binding);
    if (!tab && !Number.isInteger(binding.tabId)) {
      return { ok: false, error: '找不到相同 Firefox 容器的來源分頁；請先開啟原下載頁。' };
    }
    if (tab && Number.isInteger(tab.id)) binding.tabId = tab.id;
    const sessionId = requestTracker.beginReauthorization({
      tabId: binding.tabId,
      sourcePageUrl: binding.sourcePageUrl,
      initialUrl: binding.resourceUrl,
      finalUrl: binding.resourceUrl,
      incognito: binding.incognito,
      cookieStoreId: binding.cookieStoreId,
      ttlMs: 5 * 60 * 1000
    });
    reauthorizationInFlight.set(normalizedId, sessionId);
    void waitForFirefoxReauthorization(normalizedId, binding, sessionId);
    return {
      ok: true,
      waiting: true,
      message: '已切換至來源分頁；請在 Firefox 重新按一次原下載，等待最多 5 分鐘。'
    };
  }

  async function handleCreatedDownload(download) {
    if (consumeManagedFallback(download)) return { ignored: true };
    if (!core.isSupportedDownloadUrl(download.url)) return { ignored: true };
    if (download.state && download.state !== 'in_progress') return { ignored: true };
    if (pendingDownloads.has(download.id)) return { ignored: true };

    const capturedRequestContext = requestTracker && typeof requestTracker.claimDownload === 'function'
      ? requestTracker.claimDownload(download)
      : null;

    let defaults = { targetDir: '', proxy: defaultProxy() };
    try {
      defaults = await storage.loadDefaults();
    } catch (_error) {
      // Settings can still be shown with empty defaults if storage is unavailable.
    }
    const pending = {
      downloadId: download.id,
      url: String(download.url),
      filename: core.fallbackFilename(download.filename || 'download.bin'),
      targetDir: defaults.targetDir || '',
      proxy: defaults.proxy || defaultProxy(),
      forceRecreate: true,
      firefoxDownloadRemoved: false,
      externalRequestId: null,
      acceptanceUnknown: false,
      closeRequested: false,
      operation: 'intercept'
    };
    if (capturedRequestContext) pending.requestContext = capturedRequestContext;
    pendingDownloads.set(download.id, pending);

    try {
      // Pause first so Firefox stops writing while the native item is being
      // cancelled; cancellation/erase immediately afterwards removes the
      // native download panel before the settings tab is shown.
      try { await browserApi.downloads.pause(download.id); } catch (_error) {
        pending.forceRecreate = false;
        const restored = await restoreAndReport(pending);
        if (!restored.ok) {
          restored.error = 'Firefox 下載未能恢復；請重新開啟下載設定頁後重試。';
          await notifyFailure(restored.error);
          await openRetrySettingsTab(download.id);
        }
        if (restored.ok) pendingDownloads.delete(download.id);
        pending.operation = null;
        return restored.ok ? { restored: true } : { restored: false, error: restored.error };
      }
      // Open the decision page before erasing the native item.  If tab
      // creation fails, the original download is still available to resume;
      // if erasing fails, the already-open page remains a retry path.
      const tab = await openSettingsTab(download.id);
      const removed = await cancelAndEraseDownload(pending);
      if (!removed && !pending.firefoxDownloadRemoved) {
        await notifyFailure('Firefox 原生下載視窗未能隱藏，請在設定頁重試。');
      }
      pending.operation = null;
      const closeResult = await processCloseRequest(pending);
      if (closeResult) {
        return closeResult.ok
          ? { restored: true }
          : { restored: false, error: closeResult.error };
      }
      return { paused: true, tabId: tab && tab.id };
    } catch (_error) {
      // A settings tab failure happens before the native item is handed off;
      // restore the original item and never create an invisible fallback.
      pending.forceRecreate = false;
      const restored = await restoreAndReport(pending);
      if (!restored.ok) {
        restored.error = 'Firefox 下載未能恢復；請重新開啟下載設定頁後重試。';
        await notifyFailure(restored.error);
        await openRetrySettingsTab(download.id);
      }
      if (restored.ok) pendingDownloads.delete(download.id);
      pending.operation = null;
      return restored.ok ? { restored: true } : { restored: false, error: restored.error };
    }
  }

  async function sendPageDownloadAction(pending, type) {
    try {
      const response = await browserApi.tabs.sendMessage(pending.pageDownload.tabId,
        { type, fallbackToken: pending.pageDownload.fallbackToken },
        { frameId: pending.pageDownload.frameId });
      return response && response.ok ? { ok: true } : {
        ok: false, error: '來源分頁未能恢復下載；請保留原 ChatGPT 分頁後重試。'
      };
    } catch (_error) {
      return { ok: false, error: '來源分頁已關閉或重新整理；請回到 ChatGPT 重新按下載。' };
    }
  }

  async function interceptPageDownload(message, sender) {
    // Firefox supplies identity; the webpage cannot select a tab/container or headers.
    let source;
    try { source = new URL(sender && sender.url); } catch (_error) { return { ok: false }; }
    if (source.protocol !== 'https:' || source.hostname !== 'chatgpt.com'
        || !sender.tab || !Number.isInteger(sender.tab.id)
        || !Number.isInteger(sender.frameId)
        || typeof message.fallbackToken !== 'string'
        || !message.fallbackToken || message.fallbackToken.length > 128
        || (message.url !== null && (!core.isSupportedDownloadUrl(message.url)
          || String(message.url).length > 48 * 1024))) return { ok: false };
    for (const existing of pendingDownloads.values()) {
      if (existing.pageDownload && existing.pageDownload.tabId === sender.tab.id
          && existing.pageDownload.frameId === sender.frameId
          && existing.pageDownload.fallbackToken === message.fallbackToken) {
        return { ok: true, downloadId: existing.downloadId };
      }
    }
    if (Array.from(pendingDownloads.values()).filter((p) => p.pageDownload).length >= 128) {
      return { ok: false };
    }
    const claim = () => message.url && requestTracker ? requestTracker.claimDownload({
      url: message.url, referrer: sender.url, tabId: sender.tab.id,
      frameId: sender.frameId, incognito: sender.tab.incognito,
      cookieStoreId: sender.tab.cookieStoreId
    }, { tabId: sender.tab.id, frameId: sender.frameId }) : null;
    let context = claim();
    // Firefox can deliver the content-script message before its onSendHeaders
    // event, even though Response.blob() has already resolved in the page.
    const captureWaitMs = Number.isFinite(runtimeOptions.pageCaptureWaitMs)
      ? Math.max(0, Math.min(1000, runtimeOptions.pageCaptureWaitMs)) : 1000;
    for (let elapsed = 0; message.url && !context && elapsed < captureWaitMs; elapsed += 25) {
      await new Promise((resolve) => setTimeout(resolve, Math.min(25, captureWaitMs - elapsed)));
      context = claim();
    }
    let defaults = { targetDir: '', proxy: defaultProxy() };
    try { defaults = await storage.loadDefaults(); } catch (_error) { /* usable defaults */ }
    const pending = {
      downloadId: nextPageDownloadId--, url: context ? context.finalUrl : '',
      filename: core.fallbackFilename(message.filename), targetDir: defaults.targetDir || '',
      proxy: defaults.proxy || defaultProxy(), requestContext: context,
      externalSupported: Boolean(context), firefoxDownloadRemoved: true,
      pageDownload: { tabId: sender.tab.id, frameId: sender.frameId, fallbackToken: message.fallbackToken },
      operation: 'intercept'
    };
    pendingDownloads.set(pending.downloadId, pending);
    try {
      await openSettingsTab(pending.downloadId);
      pending.operation = null;
      await processCloseRequest(pending);
      return { ok: true, downloadId: pending.downloadId };
    } catch (_error) {
      pendingDownloads.delete(pending.downloadId);
      return { ok: false };
    }
  }

  async function submitExternalDownload(downloadId, form, startIntentUnixMs) {
    const pagePending = pendingDownloads.get(Number(downloadId));
    if (pagePending && pagePending.externalSupported === false) return {
      ok: false, error: '此檔案只存在於網頁記憶體，未能確認原始 HTTP 請求；請選擇「使用 Firefox」。'
    };
    const pending = pendingDownloads.get(Number(downloadId));
    if (!pending) return { ok: false, error: '找不到暫停中的下載。' };
    if (pending.operation) return { ok: false, error: '此下載仍在處理中，請稍候再試。' };
    const validationError = validateForm(form);
    if (validationError) return { ok: false, error: validationError };
    pending.operation = 'submit';

    if (!pending.externalRequestId) {
      pending.externalRequestId = `enqueue-${pending.downloadId}-${now()}-${Math.random().toString(36).slice(2)}`;
    }
    const capturedFinalUrl = pending.requestContext && pending.requestContext.finalUrl;
    const transferUrl = core.isSupportedDownloadUrl(capturedFinalUrl)
      ? String(capturedFinalUrl)
      : pending.url;
    const transferPending = transferUrl === pending.url
      ? pending
      : { ...pending, url: transferUrl };
    const requestContext = await requestContextForEnqueue(transferPending);
    const request = {
      ...core.buildEnqueueMessage(
        transferPending,
        form,
        pending.externalRequestId,
        requestContext
      ),
      ...startupFields(true, startIntentUnixMs)
    };
    let accepted = false;
    let nativeFailureCode = null;
    let nativeFailureDetail = null;
    let firefoxRestored = false;
    try {
      nativeFailureDetail = core.requestContextDiagnostic(request.request_context);
      if (nativeFailureDetail) {
        nativeFailureCode = 'invalid_request_context';
        throw new Error('Request context validation failed');
      }
      const response = await sendNativeWithRetry(request);
      if (!response || response.type !== 'enqueue_result' || !response.ok) {
        nativeFailureCode = nativeErrorCode(response && response.error);
        nativeFailureDetail = core.nativeContextDiagnostic(response && response.error);
        if (response && response.type === 'enqueue_result'
            && response.error && response.error.code === 'engine_timeout') {
          // The engine may still persist the task after the IPC wait expires.
          // Keep the settings page and the request id so retrying reconciles
          // with the persisted task instead of restoring Firefox and creating
          // a duplicate download.
          await notifyFailure('Curl Downloader 仍在處理此任務；請保留設定頁並稍後重試。');
          pending.acceptanceUnknown = true;
          return {
            ok: false,
            code: 'enqueue_pending',
            error: 'Curl Downloader 仍在處理此任務；請保留設定頁並稍後重試。'
          };
        }
        throw new Error('Curl Downloader 未接收任務');
      }
      accepted = true;
      pending.acceptanceUnknown = false;
      if (response.task_id !== undefined) {
        await rememberTaskBinding(response.task_id, pending.requestContext);
      }
      if (!pending.firefoxDownloadRemoved && !(await cancelAndEraseDownload(pending))) {
        await notifyFailure('Curl Downloader 已接收任務，但 Firefox 原下載未能清理。');
        const taskCancelled = await cancelAcceptedOrKeepPending(pending, response.task_id);
        return {
          ok: false,
          code: 'firefox_cleanup_failed',
          taskId: response.task_id,
          taskCancelled,
          error: taskCancelled
            ? 'Curl Downloader 任務已取消，但 Firefox 原下載仍未能隱藏；請按「使用 Firefox」重試。'
            : 'Firefox 原下載仍未能隱藏，且 Curl Downloader 任務未能取消；請勿恢復 Firefox，稍後重試。'
        };
      }
      let awaitingFileDecision = response.awaiting_file_decision;
      if (awaitingFileDecision === undefined && response.task_id !== undefined) {
        try {
          const summary = await sendNativeWithRetry({
            type: 'list_tasks',
            ...passiveStartupFields()
          });
          const task = summary && Array.isArray(summary.tasks)
            ? summary.tasks.find((item) => Number(item.task_id) === Number(response.task_id))
            : null;
          awaitingFileDecision = task && (
            task.status === 'awaiting_file_decision' ||
            task.status === 'AwaitingFileDecision'
          );
        } catch (_error) {
          awaitingFileDecision = false;
        }
      }
      pendingDownloads.delete(pending.downloadId);
      restartDelayMs = 500;
      if (pending.pageDownload) await sendPageDownloadAction(pending, 'release-page-download');
      restartCooldownUntil = 0;
      void refreshTaskStatus();
      try {
        await storage.saveDefaults(form);
      } catch (_error) {
        // Saving defaults must never change the already accepted download.
      }
      return {
        ok: true,
        taskId: response.task_id,
        awaitingFileDecision: Boolean(awaitingFileDecision)
      };
    } catch (_error) {
      if (!accepted) {
        if (pending.acceptanceUnknown) {
          await notifyFailure('Curl Downloader 任務狀態仍未確認；請保留設定頁並稍後重試。');
          return {
            ok: false,
            code: 'enqueue_pending',
            error: 'Curl Downloader 任務狀態仍未確認；請保留設定頁並稍後重試。'
          };
        }
        const failureCode = nativeFailureCode || nativeErrorCode(_error);
        const diagnosis = failureCode ? `（${failureCode}）` : '';
        // Try resuming first for compatibility with a Firefox item that was
        // cancelled too late; restoreFirefoxDownload falls back to a fresh
        // Firefox item if resume is rejected after erase.
        pending.forceRecreate = false;
        const restored = await restoreAndReport(pending);
        firefoxRestored = restored.ok;
        await notifyFailure(`Native host 未能接收下載${diagnosis}，${restored.ok ? '已恢復 Firefox。' : 'Firefox 備援未能恢復。'}`);
        if (restored.ok) pendingDownloads.delete(pending.downloadId);
        else await notifyFailure(restored.error);
        nativeFailureCode = failureCode;
      }
      return {
        ok: false,
        code: nativeFailureCode || 'native_unavailable',
        nativeErrorCode: nativeFailureCode || undefined,
        firefoxRestored,
        error: `Native host 未能接收下載${nativeFailureCode ? `（${nativeFailureCode}）` : ''}${nativeFailureDetail ? `；原因：${nativeFailureDetail}` : ''}；請在來源頁再次按下載以重新開啟設定。`
      };
    } finally {
      if (pendingDownloads.get(pending.downloadId) === pending && pending.operation === 'submit') {
        pending.operation = null;
        await processCloseRequest(pending);
      }
    }
  }

  function validTaskId(value) {
    const taskId = Number(value);
    return Number.isSafeInteger(taskId) && taskId >= 0 ? taskId : null;
  }

  async function listTasks(options = {}) {
    const intent = Number(options.startIntentUnixMs);
    const startup = Number.isFinite(intent) && intent > 0
      ? startupFields(true, intent)
      : passiveStartupFields();
    try {
      const response = await sendNativeWithRetry({
        type: 'list_tasks',
        ...startup
      });
      if (!response || response.type !== 'task_list' || !Array.isArray(response.tasks)) {
        if (response && response.type === 'error') {
          const nativeError = response.error || {};
          return {
            ok: false,
            code: nativeError.code || 'native_unavailable',
            error: nativeError.message || 'Curl Downloader Native host 無法完成請求。'
          };
        }
        return { ok: false, error: '無法讀取 Curl Downloader 任務。' };
      }
      return { ok: true, tasks: response.tasks };
    } catch (_error) {
      return nativeUnavailable('Curl Downloader 未啟動或尚未註冊 Native host，無法讀取任務。');
    }
  }

  async function sendTaskAction(message) {
    const taskId = validTaskId(message.taskId);
    if (taskId === null) return { ok: false, error: '任務編號無效。' };
    const nativeType = {
      'show-task': 'show_task',
      'open-file': 'open_file',
      'open-folder': 'open_folder',
      'resolve-file-conflict': 'resolve_file_conflict'
    }[message.type];
    try {
      const request = { type: nativeType, task_id: taskId, ...passiveStartupFields() };
      if (message.type === 'resolve-file-conflict') request.decision = message.decision;
      const response = await sendNativeWithRetry(request);
      if (!response || response.type !== 'action_result') {
        return { ok: false, error: 'Curl Downloader 未能完成操作。' };
      }
      if (!response.ok) {
        return {
          ok: false,
          error: response.error && response.error.message
            ? response.error.message
            : 'Curl Downloader 未能完成操作。'
        };
      }
      return { ok: true };
    } catch (_error) {
      return nativeUnavailable('Curl Downloader 未啟動或尚未註冊 Native host。');
    }
  }

  async function handleRuntimeMessage(message, sender) {
    if (!message || typeof message !== 'object') return { ok: false, error: '訊息無效' };
    if (message.type === 'intercept-page-download') return interceptPageDownload(message, sender);
    const id = Number(message.downloadId);
    if (message.type === 'get-pending') {
      const pending = pendingDownloads.get(id);
      return pending ? { ok: true, download: clonePending(pending) } : { ok: false, error: '找不到下載項目。' };
    }
    if (message.type === 'submit-external') return submitExternalDownload(id, message.form, message.startIntentUnixMs);
    if (message.type === 'restore-firefox' || message.type === 'fallback') {
      const pending = pendingDownloads.get(id);
      if (!pending) return { ok: false, error: '找不到下載項目。' };
      if (pending.operation) return { ok: false, error: '此下載仍在處理中，請稍候再試。' };
      if (pending.acceptanceUnknown) {
        return { ok: false, error: 'Curl Downloader 任務狀態尚未確認，請先按「提交」重試。' };
      }
      pending.operation = message.type === 'restore-firefox' ? 'restore' : 'fallback';
      try {
        if (pending.acceptedTaskId !== undefined) {
          const cancelled = await cancelPendingCurlTask(pending);
          if (!cancelled) {
            await openRetrySettingsTab(id);
            return { ok: false, error: 'Curl Downloader 任務尚未取消，為避免重複下載請稍後重試。' };
          }
        }
        const result = await restoreFirefoxDownload(pending);
        if (result.ok) pendingDownloads.delete(id);
        return result;
      } finally {
        if (pendingDownloads.get(id) === pending) {
          pending.operation = null;
          await processCloseRequest(pending);
        }
      }
    }
    if (message.type === 'cancel-download') {
      const pending = pendingDownloads.get(id);
      if (!pending) return { ok: false, error: '找不到下載項目。' };
      if (pending.operation) return { ok: false, error: '此下載仍在處理中，請稍候再試。' };
      if (pending.acceptanceUnknown) {
        return { ok: false, error: 'Curl Downloader 任務狀態尚未確認，請先按「提交」重試。' };
      }
      pending.operation = 'cancel';
      try {
        if (pending.acceptedTaskId !== undefined) {
          const cancelled = await cancelPendingCurlTask(pending);
          if (!cancelled) {
            await openRetrySettingsTab(id);
            return { ok: false, error: 'Curl Downloader 任務尚未取消，請稍後重試。' };
          }
        }
        const result = await cancelFirefoxDownload(pending);
        if (result.ok) pendingDownloads.delete(id);
        return result;
      } finally {
        if (pendingDownloads.get(id) === pending) {
          pending.operation = null;
          await processCloseRequest(pending);
        }
      }
    }
    if (message.type === 'pick-folder') {
      try {
        const response = await sendNativeWithRetry({ type: 'pick_folder', ...startupFields(true, message.startIntentUnixMs) });
        if (response && response.type === 'folder') {
          return {
            ok: Boolean(response.ok),
            targetDir: response.target_dir || '',
            error: response.error && response.error.message ? response.error.message : null
          };
        }
        return { ok: false, error: '無法開啟目錄選擇器。' };
      } catch (_error) {
        return nativeUnavailable('Curl Downloader 未啟動或尚未註冊 Native host，無法開啟目錄選擇器。');
      }
    }
    if (message.type === 'get-task-summary') {
      return refreshTaskStatus({ fromPopup: true, startIntentUnixMs: message.startIntentUnixMs });
    }
    if (message.type === 'reauthorize-firefox') {
      return startFirefoxReauthorization(message.taskId);
    }
    if (message.type === 'popup-open') {
      popupOpen = true;
      updateNativeKeepAlive();
      return { ok: true };
    }
    if (message.type === 'popup-close') {
      popupOpen = false;
      updateNativeKeepAlive();
      return { ok: true };
    }
    if (message.type === 'show-task' || message.type === 'open-file' || message.type === 'open-folder') {
      return sendTaskAction(message);
    }
    if (message.type === 'resolve-file-conflict') return sendTaskAction(message);
    if (message.type === 'get-defaults') {
      try {
        const context = pendingDownloads.get(message.downloadId)?.requestContext;
        let site = message.site;
        let destination;
        try {
          if (context?.initialUrl) site = new URL(context.initialUrl).hostname;
          if (context?.finalUrl) destination = new URL(context.finalUrl).hostname;
        } catch (_error) { /* use available hosts only */ }
        const response = await sendNativeWithRetry({ type: 'get_defaults', ...(site ? { site } : {}), ...(destination ? { destination } : {}), ...startupFields(Boolean(message.autoStart), message.startIntentUnixMs) });
        return response && response.type === 'defaults'
          ? { ok: true, targetDir: response.target_dir || '', ...(response.site_rule ? { siteRule: response.site_rule } : {}) }
          : { ok: false, error: '無法讀取 Curl Downloader 預設目錄。' };
      } catch (_error) {
        return nativeUnavailable();
      }
    }
    return { ok: false, error: '未知訊息類型' };
  }

  if (browserApi && browserApi.downloads && browserApi.downloads.onCreated) {
    browserApi.downloads.onCreated.addListener((download) => { void handleCreatedDownload(download); });
  }

  function stripUrlQuery(value) {
    try {
      const url = new URL(String(value));
      if (url.protocol !== 'http:' && url.protocol !== 'https:') return '';
      url.search = '';
      url.hash = '';
      return url.toString();
    } catch (_error) {
      return '';
    }
  }

  function urlOrigin(value) {
    try {
      const url = new URL(String(value));
      return url.origin;
    } catch (_error) {
      return '';
    }
  }

  function bindingFromRequestContext(requestContext) {
    if (!requestContext || typeof requestContext !== 'object') return null;
    const sourcePageUrl = stripUrlQuery(requestContext.sourcePageUrl || '');
    const resourceUrl = stripUrlQuery(requestContext.finalUrl || requestContext.initialUrl || '');
    if (!sourcePageUrl || !resourceUrl) return null;
    return {
      sourcePageUrl,
      sourceOrigin: urlOrigin(sourcePageUrl),
      resourceUrl,
      tabId: Number.isInteger(requestContext.tabId) ? requestContext.tabId : null,
      incognito: Boolean(requestContext.incognito),
      cookieStoreId: requestContext.cookieStoreId === undefined || requestContext.cookieStoreId === null
        ? null
        : String(requestContext.cookieStoreId)
    };
  }

  async function rememberTaskBinding(taskId, requestContext) {
    const binding = bindingFromRequestContext(requestContext);
    if (!binding || taskId === undefined || taskId === null) return;
    taskBindings.set(Number(taskId), binding);
    if (storage && typeof storage.saveTaskBinding === 'function') {
      try { await storage.saveTaskBinding(taskId, binding); } catch (_error) { /* best effort */ }
    }
  }

  async function loadTaskBinding(taskId) {
    const normalizedId = Number(taskId);
    if (taskBindings.has(normalizedId)) return taskBindings.get(normalizedId);
    if (!storage || typeof storage.loadTaskBinding !== 'function') return null;
    try {
      const binding = await storage.loadTaskBinding(normalizedId);
      if (binding) taskBindings.set(normalizedId, binding);
      return binding;
    } catch (_error) {
      return null;
    }
  }
  if (browserApi && browserApi.webRequest && requestTracker) {
    const filters = { urls: ['http://*/*', 'https://*/*'] };
    const addWebRequestListener = (event, listener, extraInfoSpec) => {
      if (!event || typeof event.addListener !== 'function') return;
      try {
        event.addListener(listener, filters, extraInfoSpec);
      } catch (_error) {
        // Unsupported Firefox versions simply fall back to public downloads.
      }
    };
    addWebRequestListener(
      browserApi.webRequest.onSendHeaders,
      (details) => { requestTracker.observeSendHeaders(details); },
      ['requestHeaders']
    );
    addWebRequestListener(
      browserApi.webRequest.onBeforeRedirect,
      (details) => { requestTracker.observeRedirect(details); }
    );
    addWebRequestListener(
      browserApi.webRequest.onCompleted,
      (details) => { requestTracker.observeComplete(details); }
    );
    addWebRequestListener(
      browserApi.webRequest.onErrorOccurred,
      (details) => {
        if (typeof requestTracker.observeError === 'function') requestTracker.observeError(details);
        else requestTracker.observeComplete(details);
      }
    );
  }
  if (browserApi && browserApi.tabs && browserApi.tabs.onRemoved) {
    browserApi.tabs.onRemoved.addListener((tabId) => {
      const downloadId = settingsTabs.get(tabId);
      if (downloadId === undefined) return;
      settingsTabs.delete(tabId);
      const pending = pendingDownloads.get(downloadId);
      if (pending) {
        if (pending.operation) {
          pending.closeRequested = true;
          return;
        }
        void restorePendingAfterTabClose(pending).then((result) => {
          if (result.ok) pendingDownloads.delete(downloadId);
          else void notifyFailure(result.error || 'Firefox 下載未能恢復；請重新開啟設定頁後重試。');
        });
      }
    });
  }
  if (browserApi && browserApi.runtime && browserApi.runtime.onMessage) {
    browserApi.runtime.onMessage.addListener(handleRuntimeMessage);
  }

  return {
    handleCreatedDownload,
    restoreFirefoxDownload,
    submitExternalDownload,
    startFirefoxReauthorization,
    handleRuntimeMessage,
    sendNativeWithRetry,
    refreshTaskStatus,
    validateForm,
    isBadgeSyncRunning: () => badgeSyncRunning
  };
});
