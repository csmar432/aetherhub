/**
 * 网关路由策略默认值唯一真相源（Single Source of Truth）。
 */
import type { RoutingPolicy } from "../ipc/types";

export const DEFAULT_ROUTING_POLICY: RoutingPolicy = {
  unifiedBareRouting: true,
  crossChannelFailover: true,
  sessionAffinity: true,
  strictProxyIsolation: false,
  channelOrder: [],
  modelPriorities: {},
  accountMachinePins: {},
  modelAliases: {},
};
