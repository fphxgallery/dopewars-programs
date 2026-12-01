# DopeWarsOnSOL programs

The two Solana programs behind [DopeWarsOnSOL](https://dopewarsonsol.com), published so anyone can check that the code running on chain is this code.

| Program | Address | What it does |
|---|---|---|
| `prize_pool` | `4NRrU96oDxZNtLYMDSWB9YMQCDRMP8RiSsm52QZRJXMx` | Takes entry fees into a round's vault, pays the top 3 when the round closes, refunds every entry if fewer than 3 wallets entered, and sends the rest to burn, stakers and the treasury. |
| `stake_pool` | `9tPxWpc3LYaDdpmVpW1juVNTTZrwyDNiEbKFsfNDsQHw` | Holds staked tokens and pays out the stakers' share. |

Both programs are upgradeable. Their upgrade authority and admin are a Squads multisig vault (`GXiRYVdB5PNTtZLaNMfzw4rZmeuhugZ6w7uXgywjYEqN` on mainnet), so changing them takes the multisig's approval.

## Verify the deployed code

The programs are built in the official reproducible image, so the build matches the program on chain byte for byte:

```bash
solana-verify verify-from-repo -u mainnet \
  --program-id 4NRrU96oDxZNtLYMDSWB9YMQCDRMP8RiSsm52QZRJXMx \
  --library-name prize_pool \
  https://github.com/fphxgallery/dopewars-programs
```

For `stake_pool`, use its address and `--library-name stake_pool`.

To build it yourself (Docker, `linux/amd64`):

```bash
docker run --rm -v "$PWD":/build -w /build solanafoundation/solana-verifiable-build:3.1.10 \
  cargo build-sbf --manifest-path programs/prize_pool/Cargo.toml -- --locked --frozen
sha256sum target/deploy/prize_pool.so
```

## Tests

The tests run each program in [LiteSVM](https://github.com/LiteSVM/litesvm) against the built `.so`:

```bash
cargo test -p prize_pool -p stake_pool
```

## Security

See [SECURITY.md](SECURITY.md).
