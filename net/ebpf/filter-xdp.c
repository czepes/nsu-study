#include <linux/types.h>

#include <bpf/bpf_endian.h>
#include <bpf/bpf_helpers.h>
#include <linux/bpf.h>
#include <linux/if_ether.h>
#include <linux/ip.h>
#include <linux/pkt_cls.h>
#include <linux/tcp.h>
#include <netinet/in.h>

struct entry {
  __u32 ip_addr;
  __u16 port;
} __attribute__((packed));

struct {
  __uint(type, BPF_MAP_TYPE_HASH);
  __type(key, struct entry);
  __type(value, __u64);
  __uint(max_entries, 10000);
} blacklist SEC(".maps");

struct {
  __uint(type, BPF_MAP_TYPE_HASH);
  __type(key, struct entry);
  __type(value, __u64);
  __uint(max_entries, 10000);
} spam_counter SEC(".maps");

SEC("xdp")
int tcp_filter(struct xdp_md *ctx) {
  void *data = (void *)(__u64)ctx->data;
  void *data_end = (void *)(__u64)ctx->data_end;

  // Ethernet header
  struct ethhdr *eth = data;
  if ((void *)(eth + 1) > data_end) {
    return XDP_PASS;
  }

  // IPv4 only
  if (eth->h_proto != bpf_htons(ETH_P_IP)) {
    return XDP_PASS;
  }

  // IP header
  struct iphdr *ip = (struct iphdr *)(eth + 1);
  if ((void *)(ip + 1) > data_end) {
    return XDP_PASS;
  }

  // TCP only
  if (ip->protocol != IPPROTO_TCP) {
    return XDP_PASS;
  }

  // TCP header
  __u32 ip_hdr_len = ip->ihl * 4;
  struct tcphdr *tcp = (struct tcphdr *)((void *)ip + ip_hdr_len);
  if ((void *)(tcp + 1) > data_end) {
    return XDP_PASS;
  }

  // Check blacklist by IP and port
  struct entry key = {.ip_addr = ip->saddr, .port = 0};
  __u64 *count = bpf_map_lookup_elem(&blacklist, &key);
  if (count) {
    __sync_fetch_and_add(count, 1);
    return XDP_DROP;
  }

  key.port = tcp->source;
  count = bpf_map_lookup_elem(&blacklist, &key);
  if (count) {
    __sync_fetch_and_add(count, 1);
    return XDP_DROP;
  }

  // Check packet data for SPAM
  __u32 tcp_hdr_len = tcp->doff * 4;
  __u8 *tcp_data = (__u8 *)tcp + tcp_hdr_len;
  __u8 *tcp_end = (__u8 *)data_end;

  int found = 0;

#pragma unroll
  for (int i = 0; i < 256; i++) {
    if (tcp_data + i + 4 > tcp_end) {
      break;
    }

    char c1 = tcp_data[i];
    char c2 = tcp_data[i + 1];
    char c3 = tcp_data[i + 2];
    char c4 = tcp_data[i + 3];

    if ((c1 == 'S' && c2 == 'P' && c3 == 'A' && c4 == 'M') ||
        (c1 == 's' && c2 == 'p' && c3 == 'a' && c4 == 'm')) {
      found = 1;
    }
  }

  if (found) {
    count = bpf_map_lookup_elem(&spam_counter, &key);
    if (count) {
      __sync_fetch_and_add(count, 1);
    } else {
      __u64 init_val = 1;
      bpf_map_update_elem(&spam_counter, &key, &init_val, BPF_ANY);
    }
    return XDP_DROP;
  }

  return XDP_PASS;
}

char _license[] SEC("license") = "GPL";
