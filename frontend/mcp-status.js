import { invoke } from "@tauri-apps/api/core";

const labels = {
  stopped: "MCP stopped",
  running: "MCP running",
  client_active: "MCP client active",
  auth_required: "MCP auth required",
  unavailable: "MCP unavailable",
};

export function monitorMcpStatus(indicator, currentCheckout) {
  const label = indicator.querySelector("span");
  let checking = false;

  async function refresh() {
    if (checking || document.hidden) return;
    const checkout = currentCheckout();
    checking = true;
    let result;
    try {
      result = await invoke("mcp_status", { checkout: checkout ?? null });
    } catch (error) {
      result = { state: "unavailable", detail: String(error) };
    } finally {
      checking = false;
    }

    if (checkout !== currentCheckout()) {
      refresh();
      return;
    }
    const { state, port, detail, repo_id } = result;
    const text = port ? `${labels[state]} · ${port}` : labels[state];
    const endpoint = port && `http://127.0.0.1:${port}/mcp`;
    const statusDetail =
      state === "client_active"
        ? "An MCP client sent a request in the last minute."
        : state === "auth_required"
          ? "The MCP server is running and requires its BRANCHLINE_MCP_TOKEN."
          : detail;
    indicator.dataset.state = state;
    indicator.title = [
      endpoint,
      repo_id && `Repository ID ${repo_id}`,
      statusDetail,
    ].filter(Boolean).join("\n");
    if (label.textContent !== text) label.textContent = text;
  }

  refresh();
  document.addEventListener("visibilitychange", refresh);
  setInterval(refresh, 5000);
  return refresh;
}
