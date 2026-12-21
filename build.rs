//! Incorpora o ícone oficial (`RT_ICON`/`RT_GROUP_ICON`) ao binário Windows.
//!
//! O recurso é montado do zero, sem dependências externas: primeiro geramos o arquivo
//! `.res` clássico e, para o linker MSVC, o mesmo recurso em um objeto COFF com seção
//! `.rsrc` (o formato que o `link.exe` consome diretamente).

use std::env;
use std::fs;
use std::path::PathBuf;

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const ICON_RESOURCE_ID: u16 = 1;
const ICON_LANGUAGE: u16 = 0x0409;

struct IconImage {
    width: u16,
    height: u16,
    bit_count: u16,
    data: Vec<u8>,
}

fn le_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn le_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn push_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn write_u16_at(out: &mut [u8], offset: usize, value: u16) {
    out[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn write_u32_at(out: &mut [u8], offset: usize, value: u32) {
    out[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn align4(value: usize) -> usize {
    (value + 3) & !3
}

fn parse_ico(bytes: &[u8]) -> Vec<IconImage> {
    assert!(
        bytes.len() >= 6,
        "assets/icon.ico: cabeçalho ICONDIR truncado"
    );
    assert_eq!(le_u16(bytes, 0), 0, "assets/icon.ico: reserved inválido");
    assert_eq!(le_u16(bytes, 2), 1, "assets/icon.ico: tipo deve ser ICO");
    let count = le_u16(bytes, 4) as usize;
    assert!(count > 0, "assets/icon.ico: nenhuma imagem");
    let table_end = 6 + count * 16;
    assert!(
        bytes.len() >= table_end,
        "assets/icon.ico: tabela de entradas truncada"
    );

    let mut images = Vec::with_capacity(count);
    for i in 0..count {
        let entry = 6 + i * 16;
        let width = match bytes[entry] {
            0 => 256,
            value => value as u16,
        };
        let height = match bytes[entry + 1] {
            0 => 256,
            value => value as u16,
        };
        let bit_count = le_u16(bytes, entry + 6);
        let size = le_u32(bytes, entry + 8) as usize;
        let offset = le_u32(bytes, entry + 12) as usize;
        assert_eq!(width, height, "assets/icon.ico: entrada {i} não é quadrada");
        assert!(size > 0, "assets/icon.ico: entrada {i} vazia");
        assert!(
            offset >= table_end,
            "assets/icon.ico: entrada {i} sobrepõe o cabeçalho"
        );
        assert!(
            offset
                .checked_add(size)
                .is_some_and(|end| end <= bytes.len()),
            "assets/icon.ico: entrada {i} fora do arquivo"
        );
        images.push(IconImage {
            width,
            height,
            bit_count,
            data: bytes[offset..offset + size].to_vec(),
        });
    }
    images
}

fn group_icon(images: &[IconImage]) -> Vec<u8> {
    let mut out = Vec::with_capacity(6 + images.len() * 14);
    push_u16(&mut out, 0);
    push_u16(&mut out, 1);
    push_u16(&mut out, images.len() as u16);
    for (index, image) in images.iter().enumerate() {
        out.push(if image.width >= 256 {
            0
        } else {
            image.width as u8
        });
        out.push(if image.height >= 256 {
            0
        } else {
            image.height as u8
        });
        out.push(0);
        out.push(0);
        push_u16(&mut out, 1);
        push_u16(&mut out, image.bit_count);
        push_u32(&mut out, image.data.len() as u32);
        push_u16(&mut out, ICON_RESOURCE_ID + index as u16);
    }
    out
}

fn write_resource(out: &mut Vec<u8>, res_type: u16, res_id: u16, lang: u16, data: &[u8]) {
    let start = out.len();
    push_u32(out, data.len() as u32);
    push_u32(out, 0);
    push_u16(out, 0xFFFF);
    push_u16(out, res_type);
    push_u16(out, 0xFFFF);
    push_u16(out, res_id);
    push_u32(out, 0);
    push_u16(out, 0x1030);
    push_u16(out, lang);
    push_u32(out, 0);
    push_u32(out, 0);
    while !(out.len() - start).is_multiple_of(4) {
        out.push(0);
    }
    let header_size = (out.len() - start) as u32;
    out[start + 4..start + 8].copy_from_slice(&header_size.to_le_bytes());
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

fn build_res(images: &[IconImage]) -> Vec<u8> {
    let mut out = Vec::new();
    for (index, image) in images.iter().enumerate() {
        write_resource(
            &mut out,
            RT_ICON,
            ICON_RESOURCE_ID + index as u16,
            ICON_LANGUAGE,
            &image.data,
        );
    }
    let group = group_icon(images);
    write_resource(
        &mut out,
        RT_GROUP_ICON,
        ICON_RESOURCE_ID,
        ICON_LANGUAGE,
        &group,
    );
    out
}

fn push_dir_header(out: &mut Vec<u8>, id_entries: u16) {
    push_u32(out, 0);
    push_u32(out, 0);
    push_u16(out, 0);
    push_u16(out, 0);
    push_u16(out, 0);
    push_u16(out, id_entries);
}

fn push_dir_entry(out: &mut Vec<u8>, id: u32, target: u32) {
    push_u32(out, id);
    push_u32(out, target);
}

fn build_resource_section(images: &[IconImage]) -> (Vec<u8>, Vec<u32>) {
    let icon_count = images.len();
    let root_off = 0usize;
    let root_size = 16 + 2 * 8;
    let type_icon_off = root_off + root_size;
    let type_icon_size = 16 + icon_count * 8;
    let type_group_off = type_icon_off + type_icon_size;
    let type_group_size = 16 + 8;
    let names_off = type_group_off + type_group_size;
    let name_dir_size = 16 + 8;
    let data_entries_off = names_off + (icon_count + 1) * name_dir_size;
    let data_entries_size = (icon_count + 1) * 16;
    let data_blobs_off = data_entries_off + data_entries_size;
    let group = group_icon(images);

    let mut next_blob = data_blobs_off;
    let mut icon_blobs = Vec::with_capacity(icon_count);
    for image in images {
        next_blob = align4(next_blob);
        icon_blobs.push(next_blob);
        next_blob += image.data.len();
    }
    next_blob = align4(next_blob);
    let group_blob = next_blob;
    let rsrc_len = group_blob + group.len();

    let mut rsrc = vec![0u8; rsrc_len];
    let mut reloc_fields = Vec::with_capacity(icon_count + 1);

    let mut root = Vec::new();
    push_dir_header(&mut root, 2);
    push_dir_entry(
        &mut root,
        RT_ICON as u32,
        0x8000_0000 | type_icon_off as u32,
    );
    push_dir_entry(
        &mut root,
        RT_GROUP_ICON as u32,
        0x8000_0000 | type_group_off as u32,
    );
    rsrc[root_off..root_off + root.len()].copy_from_slice(&root);

    let mut type_icon = Vec::new();
    push_dir_header(&mut type_icon, icon_count as u16);
    for index in 0..icon_count {
        let name_dir = names_off + index * name_dir_size;
        push_dir_entry(
            &mut type_icon,
            (ICON_RESOURCE_ID + index as u16) as u32,
            0x8000_0000 | name_dir as u32,
        );
    }
    rsrc[type_icon_off..type_icon_off + type_icon.len()].copy_from_slice(&type_icon);

    let mut type_group = Vec::new();
    push_dir_header(&mut type_group, 1);
    let group_name_dir = names_off + icon_count * name_dir_size;
    push_dir_entry(
        &mut type_group,
        ICON_RESOURCE_ID as u32,
        0x8000_0000 | group_name_dir as u32,
    );
    rsrc[type_group_off..type_group_off + type_group.len()].copy_from_slice(&type_group);

    for index in 0..=icon_count {
        let name_dir_off = names_off + index * name_dir_size;
        let data_entry_off = data_entries_off + index * 16;
        let mut name_dir = Vec::new();
        push_dir_header(&mut name_dir, 1);
        push_dir_entry(&mut name_dir, ICON_LANGUAGE as u32, data_entry_off as u32);
        rsrc[name_dir_off..name_dir_off + name_dir.len()].copy_from_slice(&name_dir);
    }

    for (index, (image, blob_off)) in images.iter().zip(icon_blobs.iter()).enumerate() {
        let entry_off = data_entries_off + index * 16;
        write_u32_at(&mut rsrc, entry_off, *blob_off as u32);
        write_u32_at(&mut rsrc, entry_off + 4, image.data.len() as u32);
        reloc_fields.push(entry_off as u32);
        rsrc[*blob_off..*blob_off + image.data.len()].copy_from_slice(&image.data);
    }
    let group_entry_off = data_entries_off + icon_count * 16;
    write_u32_at(&mut rsrc, group_entry_off, group_blob as u32);
    write_u32_at(&mut rsrc, group_entry_off + 4, group.len() as u32);
    reloc_fields.push(group_entry_off as u32);
    rsrc[group_blob..group_blob + group.len()].copy_from_slice(&group);

    (rsrc, reloc_fields)
}

fn build_coff_object(rsrc: &[u8], reloc_fields: &[u32], machine: u16, reloc_type: u16) -> Vec<u8> {
    let raw_len = align4(rsrc.len());
    let reloc_count = reloc_fields.len();
    let raw_off = 20 + 40;
    let reloc_off = raw_off + raw_len;
    let sym_off = reloc_off + reloc_count * 10;
    let sym_count = 2usize;
    let str_off = sym_off + sym_count * 18;
    let mut out = vec![0u8; str_off + 4];

    write_u16_at(&mut out, 0, machine);
    write_u16_at(&mut out, 2, 1);
    write_u32_at(&mut out, 4, 0);
    write_u32_at(&mut out, 8, sym_off as u32);
    write_u32_at(&mut out, 12, sym_count as u32);
    write_u16_at(&mut out, 16, 0);
    write_u16_at(&mut out, 18, 0);

    out[20..28].copy_from_slice(b".rsrc\0\0\0");
    write_u32_at(&mut out, 28, rsrc.len() as u32);
    write_u32_at(&mut out, 32, 0);
    write_u32_at(&mut out, 36, raw_len as u32);
    write_u32_at(&mut out, 40, raw_off as u32);
    write_u32_at(&mut out, 44, reloc_off as u32);
    write_u32_at(&mut out, 48, 0);
    write_u16_at(&mut out, 52, reloc_count as u16);
    write_u16_at(&mut out, 54, 0);
    write_u32_at(&mut out, 56, 0x4000_0040);

    out[raw_off..raw_off + rsrc.len()].copy_from_slice(rsrc);

    for (index, field_off) in reloc_fields.iter().enumerate() {
        let off = reloc_off + index * 10;
        write_u32_at(&mut out, off, *field_off);
        write_u32_at(&mut out, off + 4, 0);
        write_u16_at(&mut out, off + 8, reloc_type);
    }

    out[sym_off..sym_off + 8].copy_from_slice(b".rsrc\0\0\0");
    write_u32_at(&mut out, sym_off + 8, 0);
    write_u16_at(&mut out, sym_off + 12, 1);
    write_u16_at(&mut out, sym_off + 14, 0);
    out[sym_off + 16] = 3;
    out[sym_off + 17] = 1;

    let aux = sym_off + 18;
    write_u32_at(&mut out, aux, rsrc.len() as u32);
    write_u16_at(&mut out, aux + 4, reloc_count as u16);
    write_u16_at(&mut out, aux + 6, 0);
    write_u32_at(&mut out, aux + 8, 0);
    write_u16_at(&mut out, aux + 12, 0);
    out[aux + 14] = 0;
    out[aux + 15] = 0;
    write_u16_at(&mut out, aux + 16, 0);

    out
}

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let ico_path = manifest_dir.join("assets").join("icon.ico");
    println!("cargo:rerun-if-changed={}", ico_path.display());

    let bytes = fs::read(&ico_path).unwrap_or_else(|e| panic!("ler {}: {e}", ico_path.display()));
    let images = parse_ico(&bytes);
    let res = build_res(&images);
    let (rsrc, reloc_fields) = build_resource_section(&images);

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let res_path = out_dir.join("instscreen.res");
    fs::write(&res_path, &res).unwrap_or_else(|e| panic!("escrever {}: {e}", res_path.display()));

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
        let (machine, reloc_type) = match arch.as_str() {
            "x86_64" => (0x8664u16, 3u16),
            "x86" => (0x014cu16, 7u16),
            other => panic!("arquitetura Windows não suportada para o ícone: {other}"),
        };
        let obj = build_coff_object(&rsrc, &reloc_fields, machine, reloc_type);
        let obj_path = out_dir.join("instscreen_icon.obj");
        fs::write(&obj_path, &obj)
            .unwrap_or_else(|e| panic!("escrever {}: {e}", obj_path.display()));
        println!("cargo:rustc-link-arg={}", obj_path.display());
    }
}
