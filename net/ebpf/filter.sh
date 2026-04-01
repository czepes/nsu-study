#!/bin/bash

if [ -z $DIRECTION ]; then
  DIRECTION=ingress
fi

if [ -z $MODE ]; then
  MODE=XDP
fi

if [[ $MODE == "XDP" ]]; then
  FILTER=filter-xdp.o
fi
if [[ $MODE == "TC" ]]; then
  FILTER=filter-tc.o
fi

INTERFACE=${1:-wlan0}
ACTION=${2}
IP=${3}
PORT=${4}

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
NC='\033[0m'

get_blacklist_id() {
  sudo bpftool map list 2>/dev/null | grep blacklist | awk '{print $1}' | tr -d ':'
}

get_spam_id() {
  sudo bpftool map list 2>/dev/null | grep spam_counter | awk '{print $1}' | tr -d ':'
}

ip_to_hex_bytes() {
  local ip=$1
  printf "%02x %02x %02x %02x" $(echo $ip | tr '.' ' ')
}

port_to_hex_bytes() {
  local port=$1
  printf "%02x %02x" $((port >> 8)) $((port & 0xFF))
}

add_rule() {
  local ip=$1
  local port=$2
  local map_id=$(get_blacklist_id)
  
  if [ -z "$map_id" ]; then
    echo -e "${RED}Error: blacklist not found${NC}"
    return 1
  fi
  
  local ip_hex=$(ip_to_hex_bytes $ip)
  local port_hex=$(port_to_hex_bytes $port)
  local key_hex="$ip_hex $port_hex"
  local value="00 00 00 00 00 00 00 00"
  
  echo "Adding rule: $ip:$port"
  echo "Key (HEX): $key_hex"
  
  sudo bpftool map update id $map_id key hex $key_hex value hex $value
  
  if [ $? -eq 0 ]; then
    echo -e "${GREEN}✓ Rule added ${NC}"
  else
    echo -e "${RED}✗ Failed to add rule${NC}"
  fi
}

remove_rule() {
  local ip=$1
  local port=$2
  local map_id=$(get_blacklist_id)
  
  if [ -z "$map_id" ]; then
      echo -e "${RED}Error: blacklist not found${NC}"
      return 1
  fi
  
  local ip_hex=$(ip_to_hex_bytes $ip)
  local port_hex=$(port_to_hex_bytes $port)
  local key_hex="$ip_hex $port_hex"
  
  echo "Removing rule: $ip:$port"
  sudo bpftool map delete id $map_id key hex $key_hex
  
  if [ $? -eq 0 ]; then
    echo -e "${GREEN}✓ Rule removed${NC}"
  else
    echo -e "${RED}✗ Failed to remove rule${NC}"
  fi
}

list_rules() {
  local bl_id=$(get_blacklist_id)
  local sp_id=$(get_spam_id)
  
  if [ -n "$bl_id" ]; then
    echo ""
    echo -e "${YELLOW}════════════════════════════════════════════${NC}"
    echo -e "${YELLOW} BLACKLIST ${NC}"
    echo -e "${YELLOW}════════════════════════════════════════════${NC}"

    local json=$(sudo bpftool map dump id $bl_id --json 2>/dev/null)
    
    if [ -z "$json" ] || [[ "$json" == "[]" ]]; then
      echo -e "${YELLOW}No rules${NC}"
    fi

    local id=0
    echo "$json" | grep -o '{[^}]*}' | while read -r obj; do
      local key_hex=$(echo "$obj" | grep -o '"key":\[[^]]*\]' | grep -oE '[0-9a-f]{2}' | head -6)
      local key_bytes=($key_hex)
      
      if [ ${#key_bytes[@]} -ge 6 ]; then
        local ip="${key_bytes[0]}.${key_bytes[1]}.${key_bytes[2]}.${key_bytes[3]}"
        local port=$(( (16#${key_bytes[4]} << 8) | 16#${key_bytes[5]} ))
        
        local val_hex=$(echo "$obj" | grep -o '"value":\[[^]]*\]' | grep -oE '[0-9a-f]{2}' | head -1)
        local count=$((16#${val_hex:-0}))
        
        if [ $count -gt 0 ]; then
          echo "$id) $ip:$port - $count packets"
        else
          echo "$id) $ip:$port - not active"
        fi
      fi

      ((id++))
    done
    
    echo -e "${YELLOW}════════════════════════════════════════════${NC}"
  else
    echo -e "${RED}Error: blacklist not found${NC}"
  fi

  if [ -n "$sp_id" ]; then
    echo ""
    echo -e "${YELLOW}════════════════════════════════════════════${NC}"
    echo -e "${YELLOW} SPAM ${NC}"
    echo -e "${YELLOW}════════════════════════════════════════════${NC}"

    json=$(sudo bpftool map dump id $sp_id --json 2>/dev/null)
    
    if [ -z "$json" ] || [[ "$json" == "[]" ]]; then
      echo -e "${YELLOW}No spam filtered${NC}"
    fi

    local id=0
    echo "$json" | grep -o '{[^}]*}' | while read -r obj; do
      local key_hex=$(echo "$obj" | grep -o '"key":\[[^]]*\]' | grep -oE '[0-9a-f]{2}' | head -6)
      local key_bytes=($key_hex)
      
      if [ ${#key_bytes[@]} -ge 6 ]; then
        local ip="${key_bytes[0]}.${key_bytes[1]}.${key_bytes[2]}.${key_bytes[3]}"
        local port=$(( (16#${key_bytes[4]} << 8) | 16#${key_bytes[5]} ))
        
        local val_hex=$(echo "$obj" | grep -o '"value":\[[^]]*\]' | grep -oE '[0-9a-f]{2}' | head -1)
        local count=$((16#${val_hex:-0}))
        
        if [ $count -gt 0 ]; then
          echo "$id) $ip:$port - $count SPAM's blocked"
        else
          echo "$id) $ip:$port - not active"
        fi
      fi

      ((id++))
    done

    echo -e "${YELLOW}════════════════════════════════════════════${NC}"
  else
    echo -e "${RED}Error: spam_counter not found${NC}"
  fi
}

stats() {
    local map_id=$(get_blacklist_id)
    
    if [ -z "$map_id" ]; then
        echo -e "${RED}Error: blacklist not found${NC}"
        return 1
    fi
    
    echo -e "${YELLOW}═══ Blocking statistics ═══${NC}"
    sudo bpftool map dump id $map_id --pretty 2>/dev/null
    echo -e "${YELLOW}═══════════════════════════${NC}"
}

load_tc() {
  echo "Loading $MODE filter to $INTERFACE..."
  
  if [ ! -f $FILTER ]; then
    echo -e "${RED}Error: Object file $FILTER not found${NC}"
    return 1
  fi

  local r=1

  if [[ $MODE == "XDP" ]]; then
    sudo ip link set dev $INTERFACE xdp off
    sudo ip link set dev $INTERFACE xdp obj $FILTER sec xdp
    r="$?"
  fi
  if [[ $MODE == "TC" ]]; then
    sudo tc filter del dev $INTERFACE $DIRECTION 2>/dev/null
    sudo tc qdisc del dev $INTERFACE $DIRECTION 2>/dev/null
    
    sudo tc qdisc add dev $INTERFACE clsact
    if [ $? -ne 0 ]; then
      echo -e "${RED}✗ Failed to create clsact${NC}"
      return 1
    fi
    
    sudo tc filter add dev $INTERFACE $DIRECTION bpf object-file $FILTER section classifier direct-action
    r="$?"
  fi

  if [ $r -eq 0 ]; then
    echo -e "${GREEN}✓ $MODE filter loaded${NC}"
    echo ""
    echo "Filter info:"
    if [[ $MODE == "XDP" ]]; then
      ip link show dev $INTERFACE
    fi 
    if [[ $MODE == "TC" ]]; then
      tc filter show dev $INTERFACE $DIRECTION
    fi
    echo ""
    
    local map_id=$(get_blacklist_id)
    if [ -n "$map_id" ]; then
      echo "blacklist: ID $map_id"
      echo "Key: 6 bytes (IP + port, packed)"
      echo "Value: 8 bytes (count)"
    fi
  else
    echo -e "${RED}✗ Failed to load filter ${NC}"
    return 1
  fi
}

unload_tc() {
  echo "Unloading $MODE filter from $INTERFACE..."
  if [[ $MODE == "XDP" ]]; then
    sudo ip link set dev $INTERFACE xdp off
  fi
  if [[ $MODE == "TC" ]]; then
    sudo tc filter del dev $INTERFACE $DIRECTION 2>/dev/null
    sudo tc qdisc del dev $INTERFACE clsact 2>/dev/null
  fi
  echo -e "${GREEN}✓ $MODE filter unloaded${NC}"
}

clear_rules() {
  local bl_id=$(get_blacklist_id)
  local sp_id=$(get_spam_id)
  
  if [ -z "$bl_id" ]; then
    echo -e "${RED}Error: blacklist not found${NC}"
  else
    echo -e "${YELLOW}Clearing blacklist...${NC}"
    
    local json=$(sudo bpftool map dump id $bl_id --json 2>/dev/null)
    
    if [ -z "$json" ] || [[ "$json" == "[]" ]]; then
      echo -e "${YELLOW}Blacklist is empty${NC}"
    else
      local count=0
      
      echo "$json" | grep -o '"key":\[[^]]*\]' | while read -r key_line; do
        local key_hex=$(echo "$key_line" | grep -oE '[0-9a-f]{2}' | tr '\n' ' ')
        key_hex="${key_hex% }"
        
        if [ -n "$key_hex" ]; then
          echo "  Removing rule: $key_hex"
          sudo bpftool map delete id $bl_id key hex $key_hex
          if [ $? -eq 0 ]; then
            count=$((count + 1))
          fi
        fi
      done

      sleep 0.5
      
      local remaining=$(sudo bpftool map dump id $bl_id --json 2>/dev/null)
      if [ -z "$remaining" ] || [[ "$remaining" == "[]" ]]; then
        echo -e "${GREEN}✓ All rules cleared ($count rules)${NC}"
      else
        echo -e "${RED}✗ Some rules are not cleared, try to reload filter${NC}"
      fi
    fi
  fi
  
  if [ -z "$sp_id" ]; then
    echo -e "${RED}Error: spam_counter not found${NC}"
  else
    echo -e "${YELLOW}Clearing spam...${NC}"
    
    local json=$(sudo bpftool map dump id $sp_id --json 2>/dev/null)
    
    if [ -z "$json" ] || [[ "$json" == "[]" ]]; then
      echo -e "${YELLOW}Spam is empty${NC}"
    else
      local count=0
      
      echo "$json" | grep -o '"key":\[[^]]*\]' | while read -r key_line; do
        local key_hex=$(echo "$key_line" | grep -oE '[0-9a-f]{2}' | tr '\n' ' ')
        key_hex="${key_hex% }"
        
        if [ -n "$key_hex" ]; then
          echo "  Removing rule: $key_hex"
          sudo bpftool map delete id $sp_id key hex $key_hex
          if [ $? -eq 0 ]; then
            count=$((count + 1))
          fi
        fi
      done

      sleep 0.5
      
      local remaining=$(sudo bpftool map dump id $sp_id --json 2>/dev/null)
      if [ -z "$remaining" ] || [[ "$remaining" == "[]" ]]; then
        echo -e "${GREEN}✓ All counters cleared ($count counters)${NC}"
      else
        echo -e "${RED}✗ Some rules are not cleared, try to reload filter${NC}"
      fi
    fi
  fi
}

status() {
  echo -e "${YELLOW}=== Status of $MODE on $INTERFACE ===${NC}"
  if [[ $MODE == "XDP" ]]; then
    ip link show dev $INTERFACE
    echo ""
  fi
  if [[ $MODE == "TC" ]]; then
    echo "QDisc:"
    tc qdisc show dev $INTERFACE 2>/dev/null || echo "  (no qdisc)"
    echo ""
    echo "$DIRECTION filters:"
    tc filter show dev $INTERFACE $DIRECTION 2>/dev/null || echo "  (no filters)"
    echo ""
  fi
  
  local bl_id=$(get_blacklist_id)
  if [ -n "$bl_id" ]; then
    echo "blacklist: ID $bl_id"
    echo "Key: 6 bytes"
    echo "Value: 8 bytes"
  else
    echo "blacklist not found"
  fi
  local sp_id=$(get_blacklist_id)
  if [ -n "$sp_id" ]; then
    echo "spam_counter: ID $sp_id"
    echo "Key: 6 bytes"
    echo "Value: 8 bytes"
  else
    echo "spam_counter not found"
  fi
}

case $ACTION in
    add)
      if [ -z "$IP" ] || [ -z "$PORT" ]; then
        echo "Usage: $0 <interface> add <IP> <port>"
        echo "Example: $0 wlan0 add 142.251.141.110 80"
      else
        add_rule $IP $PORT
      fi
      ;;
    remove)
      if [ -z "$IP" ] || [ -z "$PORT" ]; then
        echo "Usage: $0 <interface> remove <IP> <port>"
        echo "Example: $0 wlan0 remove 142.251.141.110 80"
      else
        remove_rule $IP $PORT
      fi
      ;;
    list)
      list_rules
      ;;
    stats)
      stats
      ;;
    load)
      load_tc
      ;;
    unload)
      unload_tc
      ;;
    clear)
      clear_rules
      ;;
    status)
      status
      ;;
    *)
      echo "Usage: $0 <interface> <command> [IP] [port]"
      echo "Mode: $MODE; filter object-file: $FILTER"
      if [[ $MODE == "TC" ]]; then
        echo "Direction: $DIRECTION"
      fi
      echo "Commands:"
      echo "  add <IP> <порт>     - Add blacklist rule"
      echo "  remove <IP> <порт>  - Remove blacklist rule"
      echo "  list                - List all rules"
      echo "  stats               - Show statistics (raw)"
      echo "  load                - Load XDP(TC) filter"
      echo "  unload              - Unload XDP(TC) filter"
      echo "  clear               - Clear all rules"
      echo "  status              - Show filter status"
      ;;
esac
