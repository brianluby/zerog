import { OS_ICON_PATHS } from "./layoutRenderer.js";
import {
  formatPeerHost,
  formatPeerPlatformLabel,
  formatRelativeTime,
  getPeerConnectionState,
  getPeerDisplayName,
  getPeerOsKind,
  isPeerConnectable,
  isPeerConnected,
  isPeerPaired,
  normalizePeerId,
} from "./peerViewModel.js";

// Re-exported so existing layout-model imports keep working; the canonical
// definition lives in peerViewModel.js.
export { normalizePeerId };

function peerPriority(peer) {
  if (peer?.is_local) {
    return 10;
  }
  let score = 0;
  if (!peer?.peer_id?.startsWith("direct-")) {
    score += 4;
  }
  if (peer?.connected) {
    score += 2;
  }
  if (peer?.discovery_status === "online") {
    score += 2;
  } else if (peer?.discovery_status === "stale") {
    score += 1;
  }
  return score;
}

export function normalizePeersSnapshot(peers) {
  const input = Array.isArray(peers) ? peers : [];
  const localPeerIds = new Set(
    input
      .filter((peer) => peer?.is_local)
      .map((peer) => normalizePeerId(peer?.peer_id))
      .filter((peerId) => peerId.length > 0),
  );

  const canonical = new Map();
  input.forEach((peer) => {
    const peerId = normalizePeerId(peer?.peer_id);
    if (!peerId) {
      return;
    }

    if (!peer?.is_local && localPeerIds.has(peerId)) {
      return;
    }

    const addr = String(peer?.addr ?? "").trim();
    if (!peer?.is_local && (addr.endsWith(":0") || addr === "0")) {
      return;
    }

    const next = {
      ...peer,
      peer_id: peerId,
    };

    const current = canonical.get(peerId);
    if (!current || peerPriority(next) > peerPriority(current)) {
      canonical.set(peerId, next);
    }
  });

  const realPeerAddrs = new Set();
  canonical.forEach((peer) => {
    if (!peer?.is_local && !peer?.peer_id?.startsWith("direct-")) {
      const addr = String(peer?.addr ?? "").trim();
      if (addr) {
        realPeerAddrs.add(addr);
      }
    }
  });

  return Array.from(canonical.values()).filter((peer) => {
    if (peer?.peer_id?.startsWith("direct-")) {
      const addr = String(peer?.addr ?? "").trim();
      if (realPeerAddrs.has(addr)) {
        return false;
      }
    }
    return true;
  });
}

export function renderPeerList({
  peers,
  state,
  ui,
  isStatusTabActive,
  appendEmptyPeerMessage,
  onPeerAction,
}) {
  const normalizedPeers = normalizePeersSnapshot(peers);
  state.peers = normalizedPeers;
  const visiblePeers = normalizedPeers.filter(
    (peer) => isPeerConnectable(peer, state.status),
  );

  if (typeof isStatusTabActive === "function" && !isStatusTabActive()) {
    return normalizedPeers;
  }

  // A rebuild must not lose the reader's place: remember the list's scroll
  // position and which row button (if any) held focus, then restore both.
  const hadFocusInList = ui.peerList.contains(document.activeElement);
  const focusedAction = hadFocusInList
    ? document.activeElement?.dataset?.peerAction
    : null;
  const focusedPeerId = hadFocusInList
    ? document.activeElement?.closest?.("[data-peer-id]")?.dataset?.peerId
    : null;
  const scrollTop = ui.peerList.scrollTop;

  const restoreView = () => {
    ui.peerList.scrollTop = scrollTop;
    if (!hadFocusInList) {
      return;
    }
    const restored = focusedPeerId
      ? Array.from(
          ui.peerList.querySelectorAll("[data-peer-id] [data-peer-action]"),
        ).find(
          (button) =>
            button.closest("[data-peer-id]")?.dataset?.peerId ===
              focusedPeerId && button.dataset.peerAction === focusedAction,
        )
      : null;
    if (restored) {
      restored.focus();
    } else {
      // The focused row is gone; land on the list itself, never on a
      // different peer's row.
      if (!ui.peerList.hasAttribute("tabindex")) {
        ui.peerList.tabIndex = -1;
      }
      ui.peerList.focus();
    }
  };

  ui.peerList.innerHTML = "";

  if (!visiblePeers.length) {
    appendEmptyPeerMessage(
      "No peers discovered. Peers appear when their engine is running.",
    );
    restoreView();
    return normalizedPeers;
  }

  const pairedPeers = visiblePeers.filter((peer) =>
    isPeerPaired(peer, state.config),
  );
  const nearbyPeers = visiblePeers.filter(
    (peer) => !isPeerPaired(peer, state.config),
  );

  const renderItem = (peer) => {
    const item = document.createElement("li");
    item.dataset.peerId = normalizePeerId(peer.peer_id);

    const connected = isPeerConnected(peer, state.status);
    const connState = getPeerConnectionState(peer, state.status);
    const pairing = connState === "pairing";
    const cancelPending =
      !connected &&
      (connState === "connecting" ||
        connState === "pairing" ||
        connState === "backoff");

    const indicator = document.createElement("span");
    const statusClass = connected
      ? "peer-status-dot--connected"
      : pairing
        ? "peer-status-dot--pairing"
        : "peer-status-dot--disconnected";
    indicator.className = `peer-status-dot ${statusClass}`;

    const main = document.createElement("div");
    main.className = "peer-main";

    const header = document.createElement("div");
    header.className = "peer-header";

    const title = document.createElement("strong");
    title.textContent = getPeerDisplayName(peer, visiblePeers);
    header.append(title);

    const platformLabel = formatPeerPlatformLabel(peer.platform);
    if (platformLabel) {
      const platformBadge = document.createElement("span");
      platformBadge.className = "peer-platform-badge";
      const osKind = getPeerOsKind(peer.platform);
      const iconPath = OS_ICON_PATHS[osKind];
      if (iconPath) {
        // Same glyphs as the layout diagram; the label stays as the tooltip
        // and accessible name.
        platformBadge.classList.add("peer-platform-badge--icon", `peer-platform-badge--${osKind}`);
        platformBadge.title = platformLabel;
        platformBadge.setAttribute("role", "img");
        platformBadge.setAttribute("aria-label", platformLabel);
        platformBadge.innerHTML =
          `<svg viewBox="0 0 24 24" width="12" height="12" fill="currentColor" aria-hidden="true">` +
          `<path d="${iconPath}"/></svg>`;
      } else {
        platformBadge.textContent = platformLabel;
      }
      header.append(platformBadge);
    }

    const meta = document.createElement("div");
    const timeLabel = formatRelativeTime(peer.last_seen_ms);

    meta.className = "peer-meta";
    meta.textContent = `${formatPeerHost(peer.addr) || peer.hostname || "LAN"} • seen ${timeLabel}`;

    main.append(header, meta);
    item.append(indicator, main);

    const actions = document.createElement("div");
    actions.className = "peer-actions";

    const actionButton = document.createElement("button");
    actionButton.type = "button";
    if (cancelPending) {
      const label =
        connState === "pairing"
          ? "Cancel pairing"
          : connState === "backoff"
            ? "Retrying..."
            : "Connecting...";
      actionButton.className = "btn btn--peer-action btn--cancel";
      actionButton.textContent = label;
      actionButton.disabled = false;
      actionButton.dataset.peerAction = "cancel";
      actionButton.title = "Cancel connection";
      actionButton.setAttribute("aria-label", `Cancel connection to ${getPeerDisplayName(peer, visiblePeers)}`);
      actionButton.addEventListener("click", () => {
        if (typeof onPeerAction === "function") {
          onPeerAction(peer.peer_id, "cancel");
        }
      });
    } else {
      actionButton.className = `btn btn--peer-action ${connected ? "btn--stop" : "btn-primary"}`;
      actionButton.textContent = connected ? "Disconnect" : "Connect";
      actionButton.dataset.peerAction = connected ? "disconnect" : "connect";
      actionButton.addEventListener("click", () => {
        if (typeof onPeerAction === "function") {
          onPeerAction(peer.peer_id, connected ? "disconnect" : "connect");
        }
      });
    }
    actions.append(actionButton);

    if (isPeerPaired(peer, state.config)) {
      const forgetButton = document.createElement("button");
      forgetButton.type = "button";
      forgetButton.className = "btn btn--peer-action btn--forget";
      forgetButton.textContent = "Forget";
      forgetButton.dataset.peerAction = "forget";
      forgetButton.addEventListener("click", () => {
        if (typeof onPeerAction === "function") {
          onPeerAction(peer.peer_id, "forget");
        }
      });
      actions.append(forgetButton);
    }

    item.append(actions);
    return item;
  };

  if (pairedPeers.length > 0) {
    pairedPeers.forEach((peer) => {
      ui.peerList.appendChild(renderItem(peer));
    });
  }

  if (nearbyPeers.length > 0) {
    const sectionHeader = document.createElement("div");
    sectionHeader.className = "peer-section-header";
    sectionHeader.textContent = "Nearby Devices";
    ui.peerList.appendChild(sectionHeader);

    nearbyPeers.forEach((peer) => {
      ui.peerList.appendChild(renderItem(peer));
    });
  }

  restoreView();
  return normalizedPeers;
}
