import type {
  BillingLedgerResponse,
  BillingUsageSummary,
  GetBillingUsageQuery,
  ListBillingLedgerQuery,
  RequestOptions,
} from "./generated.ts";
import type { FetchTransport } from "./transport.ts";

export class BillingClient {
  private readonly transport: FetchTransport;

  constructor(transport: FetchTransport) {
    this.transport = transport;
  }

  async usage(
    query?: GetBillingUsageQuery,
    options?: RequestOptions,
  ): Promise<BillingUsageSummary> {
    return this.transport.request<BillingUsageSummary>(
      "GET",
      "/v1/billing/usage",
      {
        ...options,
        query: query as
          | Record<string, string | number | boolean | undefined>
          | undefined,
      },
    );
  }

  async ledger(
    query?: ListBillingLedgerQuery,
    options?: RequestOptions,
  ): Promise<BillingLedgerResponse> {
    return this.transport.request<BillingLedgerResponse>(
      "GET",
      "/v1/billing/ledger",
      {
        ...options,
        query: query as
          | Record<string, string | number | boolean | undefined>
          | undefined,
      },
    );
  }
}
