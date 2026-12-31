(function () {
  'use strict';

  const params = new URLSearchParams(window.location.search);
  const downloadId = Number(params.get('downloadId'));
  const formElement = document.getElementById('download-form');
  const statusElement = document.getElementById('status');
  const proxyFields = document.getElementById('proxy-fields');
  const submitButton = document.getElementById('submit-external');
  const retryButton = document.getElementById('retry-native');
  const cancelButton = document.getElementById('cancel');
  const conflictElement = document.getElementById('file-conflict');
  const overwriteButton = document.getElementById('overwrite-task');
  const cancelTaskButton = document.getElementById('cancel-task');
  let pending;
  let acceptedTaskId = null;
  let firefoxRestored = false;

  function setStatus(message, kind) {
    statusElement.textContent = message;
    statusElement.className = `status ${kind || ''}`.trim();
  }

  function setProxyEnabled(enabled) {
    proxyFields.setAttribute('aria-disabled', String(!enabled));
    for (const field of proxyFields.querySelectorAll('input, select')) {
      field.disabled = !enabled;
    }
  }

  const mode = document.getElementById('download-mode');
  const segments = document.getElementById('segments');
  function updateMode() {
    segments.disabled = ['smart', 'single'].includes(mode.value);
    document.getElementById('concurrency-field').style.display = segments.disabled ? 'none' : '';
    document.getElementById('concurrency-label').textContent = mode.value === 'fixed' ? '並行下載目標' : '並行下載上限';
  }
  let siteRule = null;
  let overridden = false;
  function overrideMode() {
    overridden = true;
    if (siteRule) document.getElementById('site-rule').textContent = '只改今次下載。網站請求頻率限制仍然生效。';
    updateMode();
  }
  mode.addEventListener('change', overrideMode);
  segments.addEventListener('input', overrideMode);

  function applyRule(response) {
    if (!response?.siteRule || overridden) return;
    siteRule = response.siteRule;
    mode.value = siteRule.mode;
    segments.value = siteRule.limit;
    const note = document.getElementById('site-rule');
    note.hidden = false;
    note.textContent = '已套用網站規則，修改只影響今次下載。' +
      (siteRule.per_second ? ' 每秒最多 ' + siteRule.per_second + ' 次請求。' : '');
    updateMode();
  }

  function fillForm(download, defaults) {
    document.getElementById('url').value = download.url || '';
    document.getElementById('filename').value = download.filename || 'download.bin';
    document.getElementById('target-dir').value = download.targetDir || defaults.targetDir || '';
    mode.value = defaults.downloadMode || 'smart';
    segments.value = defaults.segments || 4;
    updateMode();
    const proxy = download.proxy || defaults.proxy;
    document.getElementById('proxy-enabled').checked = Boolean(proxy.enabled);
    document.getElementById('proxy-protocol').value = proxy.protocol || 'http';
    document.getElementById('proxy-host').value = proxy.host || '';
    document.getElementById('proxy-port').value = proxy.port || 8080;
    document.getElementById('proxy-username').value = proxy.username || '';
    document.getElementById('proxy-password').value = '';
    setProxyEnabled(Boolean(proxy.enabled));
  }

  function readForm() {
    return {
      filename: document.getElementById('filename').value.trim(),
      targetDir: document.getElementById('target-dir').value.trim(),
      downloadMode: mode.value,
      inheritSite: !overridden && Boolean(siteRule),
      siteOverride: Boolean(siteRule),
      segments: mode.value === 'single' ? 1 : segments.disabled && !segments.valueAsNumber ? 4 : segments.valueAsNumber,
      proxy: {
        enabled: document.getElementById('proxy-enabled').checked,
        protocol: document.getElementById('proxy-protocol').value,
        host: document.getElementById('proxy-host').value.trim(),
        port: document.getElementById('proxy-port').value,
        username: document.getElementById('proxy-username').value,
        password: document.getElementById('proxy-password').value
      }
    };
  }

  async function closeSettingsPage() {
    try {
      if (browser.tabs && browser.tabs.getCurrent && browser.tabs.remove) {
        const tab = await browser.tabs.getCurrent();
        if (tab && tab.id !== undefined) {
          await browser.tabs.remove(tab.id);
          return;
        }
      }
    } catch (_error) {
      // Fall back to closing the extension page below.
    }
    window.close();
  }

  async function restoreFirefox() {
    const button = document.getElementById('use-firefox');
    if (button) button.disabled = true;
    try {
      const response = await browser.runtime.sendMessage({ type: 'restore-firefox', downloadId });
      if (!response || !response.ok) {
        throw new Error(response && response.error
          ? response.error
          : 'Firefox 下載未能恢復；請稍後重試。');
      }
      await closeSettingsPage();
    } catch (error) {
      if (button) button.disabled = false;
      setStatus(error.message || 'Firefox 下載未能恢復；請稍後重試。', 'error');
    }
  }

  async function cancelDownload() {
    if (firefoxRestored) {
      await closeSettingsPage();
      return;
    }
    cancelButton.disabled = true;
    try {
      const response = await browser.runtime.sendMessage({ type: 'cancel-download', downloadId });
      if (!response || !response.ok) {
        throw new Error(response && response.error ? response.error : 'Firefox 下載未能取消。');
      }
      await closeSettingsPage();
    } catch (error) {
      cancelButton.disabled = false;
      setStatus(error.message || 'Firefox 下載未能取消。', 'error');
    }
  }

  function showFileConflict(taskId) {
    acceptedTaskId = taskId;
    conflictElement.hidden = false;
    formElement.hidden = true;
    setStatus('下載已建立，但目標檔案已存在；請選擇覆蓋或取消任務。');
  }

  async function resolveFileConflict(decision) {
    if (acceptedTaskId === null) return;
    overwriteButton.disabled = true;
    cancelTaskButton.disabled = true;
    try {
      const response = await browser.runtime.sendMessage({
        type: 'resolve-file-conflict',
        taskId: acceptedTaskId,
        decision
      });
      if (!response || !response.ok) {
        throw new Error(response && response.error ? response.error : '無法處理檔案衝突。');
      }
      setStatus(decision === 'overwrite' ? '已選擇覆蓋，下載完成後會替換舊檔。' : '已取消下載任務。', 'success');
      await closeSettingsPage();
    } catch (error) {
      overwriteButton.disabled = false;
      cancelTaskButton.disabled = false;
      setStatus(error.message || '無法處理檔案衝突。', 'error');
    }
  }

  async function loadNativeDefaults(manual) {
    retryButton.hidden = !manual;
    retryButton.disabled = true;
    setStatus('正在等待 Curl Downloader…');
    try {
      let site;
      try { site = new URL(pending.download.url).hostname; } catch (_error) { /* no applicable host */ }
      const response = await browser.runtime.sendMessage({ type: 'get-defaults', downloadId, ...(site ? { site } : {}), autoStart: Boolean(manual), startIntentUnixMs: manual ? Date.now() : undefined });
      if (response && response.ok) {
        retryButton.hidden = true;
        return response;
      }
      retryButton.hidden = false;
      return response || {
        ok: false,
        error: 'Curl Downloader 未啟動或尚未註冊 Native host。'
      };
    } catch (_error) {
      retryButton.hidden = false;
      return {
        ok: false,
        error: 'Curl Downloader 未啟動或尚未註冊 Native host。'
      };
    } finally {
      retryButton.disabled = false;
    }
  }

  function applyNativeDefaults(response) {
    applyRule(response);
    if (response && response.ok && response.targetDir) {
      document.getElementById('target-dir').value = response.targetDir;
    }
  }

  async function submitExternal(event) {
    event.preventDefault();
    const form = readForm();
    if (!form.filename || !form.targetDir) {
      setStatus('請填寫下載名稱及絕對下載目錄。', 'error');
      return;
    }
    submitButton.disabled = true;
    setStatus('正在交給 Curl Downloader…');
    try {
      const response = await browser.runtime.sendMessage({ type: 'submit-external', downloadId, form, startIntentUnixMs: Date.now() });
      if (!response || !response.ok) {
        const message = response && response.error ? response.error : 'Native host 未能接收任務';
        if (response && response.firefoxRestored) {
          firefoxRestored = true;
          cancelButton.textContent = '關閉';
          document.getElementById('use-firefox').hidden = true;
          document.getElementById('browse').disabled = true;
          retryButton.hidden = true;
          setStatus(`${message} 已由 Firefox 接手；如要再交給 Curl Downloader，請回到來源頁重新按下載。`, 'error');
          return;
        }
        throw new Error(message);
      }
      try {
        await CurlExtensionStorage.saveDefaults(form);
      } catch (_error) {
        // The accepted task and conflict decision remain usable even when
        // Firefox storage is unavailable or over quota.
      }
      if (response.awaitingFileDecision) {
        showFileConflict(response.taskId);
        return;
      }
      setStatus('已交給 Curl Downloader。', 'success');
      await closeSettingsPage();
    } catch (error) {
      submitButton.disabled = false;
      setStatus(error.message || '提交失敗，已恢復 Firefox 下載。', 'error');
    }
  }

  document.getElementById('proxy-enabled').addEventListener('change', (event) => {
    setProxyEnabled(event.target.checked);
  });
  document.getElementById('browse').addEventListener('click', async () => {
    const response = await browser.runtime.sendMessage({ type: 'pick-folder', downloadId, startIntentUnixMs: Date.now() });
    if (response && response.ok && response.targetDir) {
      document.getElementById('target-dir').value = response.targetDir;
    } else if (response && response.error) {
      retryButton.hidden = false;
      setStatus(response.error, 'error');
    }
  });
  retryButton.addEventListener('click', async () => {
    const response = await loadNativeDefaults(true);
    if (response && response.ok) {
      applyNativeDefaults(response);
      setStatus('已連線到 Curl Downloader；原 Firefox 下載已攔截，請選擇處理方式。');
    } else {
      setStatus(`${response && response.error ? response.error : 'Curl Downloader 未啟動或尚未註冊 Native host。'}；啟動後再按「重試」。`, 'error');
    }
  });
  formElement.addEventListener('submit', submitExternal);
  document.getElementById('use-firefox').addEventListener('click', restoreFirefox);
  cancelButton.addEventListener('click', cancelDownload);
  overwriteButton.addEventListener('click', () => { void resolveFileConflict('overwrite'); });
  cancelTaskButton.addEventListener('click', () => { void resolveFileConflict('cancel'); });

  (async () => {
    if (!Number.isInteger(downloadId)) {
      setStatus('找不到下載項目。', 'error');
      return;
    }
    try {
      pending = await browser.runtime.sendMessage({ type: 'get-pending', downloadId });
      if (!pending || !pending.ok) {
        throw new Error('找不到下載項目。');
      }
      const defaults = await CurlExtensionStorage.loadDefaults();
      if (pending.download.externalSupported === false) {
        fillForm(pending.download, defaults);
        submitButton.disabled = true;
        retryButton.hidden = true;
        setStatus('此下載是網頁產生的 blob 檔案，未能確認可供 curl 使用的原始 HTTP 請求。請選擇「使用 Firefox」，或取消後在原 ChatGPT 分頁重試。', 'error');
        return;
      }
      const nativeDefaults = await loadNativeDefaults(true);
      fillForm({
        ...pending.download,
        targetDir: pending.download.targetDir || (nativeDefaults && nativeDefaults.targetDir) || ''
      }, defaults);
      applyRule(nativeDefaults);
      if (nativeDefaults && nativeDefaults.ok === false && nativeDefaults.error) {
        setStatus(`${nativeDefaults.error}；請先啟動 Curl Downloader，完成註冊後按「重試」。`, 'error');
      } else {
        setStatus('原 Firefox 下載已攔截，請選擇處理方式。');
      }
    } catch (error) {
      setStatus(error.message || '讀取下載資料失敗。', 'error');
      formElement.querySelectorAll('input, select, button').forEach((field) => { field.disabled = true; });
    }
  })();
})();
