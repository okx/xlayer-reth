package rpc

import (
	"bytes"
	"context"
	"encoding/json"
	"math/big"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"sync/atomic"
	"testing"
	"time"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/common/hexutil"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/crypto"
	gethrpc "github.com/ethereum/go-ethereum/rpc"
	"github.com/stretchr/testify/require"
)

// Seed the same config and policy slots as op-revm, without a dependency on L1
// deposits or block production. The policy becomes effective at block one.
func disabledSenderGenesis(t *testing.T, dir string, sender common.Address) string {
	t.Helper()
	data, err := os.ReadFile("../../../crates/chainspec/res/genesis/xlayer-devnet.json")
	require.NoError(t, err)
	var genesis map[string]any
	require.NoError(t, json.Unmarshal(data, &genesis))
	delete(genesis["config"].(map[string]any), "legacyXLayerBlock")
	delete(genesis, "parentHash")
	genesis["number"] = "0x0"
	policy := common.HexToAddress("0xdc64a140aa3e981100a9beca4e685f962f0cf6c9")
	config := make(map[common.Hash]common.Hash)
	put := func(label string, words ...int64) {
		slot := crypto.Keccak256Hash([]byte(label)).Big()
		for _, word := range words {
			config[common.BigToHash(slot)] = common.BigToHash(big.NewInt(word))
			slot.Add(slot, big.NewInt(1))
		}
	}
	// Explicit config + EOA_SIGN_POLICY. ABI encoding of [(5, [policy])].
	put("xlayer.config.v2.new", 1|1<<5, 1, 7)
	put("xlayer.config.v2.new.configs", 32, 1, 32, 5, 64, 1, 0)
	last := crypto.Keccak256Hash([]byte("xlayer.config.v2.new.configs")).Big()
	config[common.BigToHash(last.Add(last, big.NewInt(6)))] = common.BytesToHash(policy.Bytes())
	enabled := common.HexToHash("0xbbd2bb1ae25990e553c061dfce2f6dfe75631151a9cc73564ed5dc376e51ab2b")
	disabled := common.HexToHash("0x4cddc5d73c4f329acdcdb5e7ffc23a678b9d3cf0acbabfb935156bf9d8dd9b06")
	key := crypto.Keccak256Hash(common.LeftPadBytes(sender.Bytes(), 32), disabled.Bytes())
	genesis["alloc"] = map[string]any{
		"786c617965720000000000000000000000000000": map[string]any{"balance": "0x1", "storage": config},
		policy.Hex(): map[string]any{"balance": "0x1", "storage": map[common.Hash]common.Hash{enabled: common.BigToHash(big.NewInt(1)), key: common.BigToHash(big.NewInt(1))}},
		sender.Hex(): map[string]string{"balance": "0xde0b6b3a7640000"},
	}
	data, err = json.Marshal(genesis)
	require.NoError(t, err)
	path := filepath.Join(dir, "genesis.json")
	require.NoError(t, os.WriteFile(path, data, 0600))
	return path
}

func TestDisabledEOARawSubmission(t *testing.T) {
	binary := os.Getenv("RUST_BINARY_PATH_OP_RETH")
	require.NotEmpty(t, binary)
	key, err := crypto.GenerateKey()
	require.NoError(t, err)
	sender := crypto.PubkeyToAddress(key.PublicKey)
	chainID := big.NewInt(195)
	signed, err := types.SignNewTx(key, types.LatestSignerForChainID(chainID), &types.DynamicFeeTx{
		ChainID: chainID, To: &sender, Gas: 21000, GasFeeCap: big.NewInt(2000000000), GasTipCap: big.NewInt(1000000000),
	})
	require.NoError(t, err)
	raw, err := signed.MarshalBinary()
	require.NoError(t, err)
	for _, mode := range []string{"local", "forwarding"} {
		t.Run(mode, func(t *testing.T) {
			dir := t.TempDir()
			genesis := disabledSenderGenesis(t, dir, sender)
			listener, err := net.Listen("tcp", "127.0.0.1:0")
			require.NoError(t, err)
			addr := listener.Addr().(*net.TCPAddr)
			require.NoError(t, listener.Close())
			args := []string{"node", "--chain", genesis, "--datadir", dir, "--disable-discovery", "--port", "0", "--authrpc.port", "0", "--ipcdisable", "--http", "--http.port", strconv.Itoa(addr.Port), "--http.api", "eth,txpool"}
			var forwarded atomic.Int32
			if mode == "forwarding" {
				server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
					forwarded.Add(1)
					http.Error(w, "unexpected forward", http.StatusBadGateway)
				}))
				defer server.Close()
				args = append(args, "--rollup.sequencer", server.URL)
			}
			ctx, cancel := context.WithTimeout(t.Context(), 45*time.Second)
			defer cancel()
			cmd := exec.CommandContext(ctx, binary, args...)
			var logs bytes.Buffer
			cmd.Stdout, cmd.Stderr = &logs, &logs
			require.NoError(t, cmd.Start())
			defer func() {
				cancel()
				_ = cmd.Wait()
				if t.Failed() {
					t.Log(logs.String())
				}
			}()
			client, err := gethrpc.DialHTTP("http://" + addr.String())
			require.NoError(t, err)
			defer client.Close()
			require.Eventually(t, func() bool {
				var id hexutil.Uint64
				return client.CallContext(ctx, &id, "eth_chainId") == nil && id == 195
			}, 30*time.Second, 100*time.Millisecond)
			for _, method := range []string{"eth_sendRawTransaction", "eth_sendRawTransactionSync"} {
				var result json.RawMessage
				err := client.CallContext(ctx, &result, method, hexutil.Encode(raw))
				var rpcErr gethrpc.Error
				require.ErrorAs(t, err, &rpcErr, method)
				require.Equal(t, -32003, rpcErr.ErrorCode(), method)
				require.EqualError(t, err, "eoa sign disabled", method)
				var pool json.RawMessage
				require.NoError(t, client.CallContext(ctx, &pool, "txpool_content"))
				require.NotContains(t, string(pool), signed.Hash().Hex())
				require.Zero(t, forwarded.Load(), method)
			}
		})
	}
}
