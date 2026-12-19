//! Compare AX11015 command sequences (Table 12) with their effects on a byte array.
//! Replay a failure with `EPHYRA_REPLAY=seed:iteration cargo test -p observerip-sim --test flash`.

use ephyra::gens;
use observerip_sim::flash::{Flash, SECTORS};
use observerip_sim::image::{ERASED, FLASH_SIZE};

#[derive(Clone, Copy, Debug, ephyra::Arbitrary)]
enum Operation {
    Program(u8),
    EraseSector,
    EraseChip,
    ResetDuringEraseSetup(#[ephyra(gen = gens::int(1usize..=5))] usize),
}

#[ephyra::test(tests = 256, seed = 11015)]
fn mixed_commands_preserve_the_expected_bytes(
    #[ephyra(gen = gens::int(0..SECTORS.len()))] sector_index: usize,
    offset: u16,
    #[ephyra(gen = gens::vec(ephyra::any::<Operation>()).len(1..=16))] operations: Vec<Operation>,
) {
    // Revisit one byte so successive programs must preserve previously cleared bits.
    let sector = &SECTORS[sector_index];
    let address = sector.start + u32::from(offset) % (sector.end - sector.start);
    let base = address & !0xFFF;
    let first = (base + 0x555, 0xAA);
    let second = (base + 0x2AA, 0x55);
    let program_setup = [first, second, (base + 0x555, 0xA0)];
    let erase_setup = [first, second, (base + 0x555, 0x80), first, second];

    // Start every sector partly programmed so an erase crossing a boundary is visible.
    let mut expected = vec![0xA5; FLASH_SIZE];
    let mut flash = Flash::new(expected.clone().into_boxed_slice());
    for operation in operations {
        let (setup, target, data) = match operation {
            Operation::Program(value) => {
                expected[address as usize] &= value;
                (&program_setup[..], address, value)
            }
            Operation::EraseSector => {
                expected[sector.start as usize..sector.end as usize].fill(ERASED);
                (&erase_setup[..], address, 0x30)
            }
            Operation::EraseChip => {
                expected.fill(ERASED);
                (&erase_setup[..], base + 0x555, 0x10)
            }
            Operation::ResetDuringEraseSetup(cycles) => (&erase_setup[..cycles], address, 0xF0),
        };
        for &(at, value) in setup {
            flash.write(at, value).expect("command setup");
        }
        flash.write(target, data).expect("final write");

        let actual = flash.contents();
        if actual != expected {
            let index = actual
                .iter()
                .zip(&expected)
                .position(|(a, b)| a != b)
                .expect("different byte");
            assert_eq!(
                actual[index], expected[index],
                "at {index:#07x} after {operation:?}"
            );
        }
    }
}
