import { Body, Controller, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller()
export class FoldersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('docs/:id/done')
  doc(@Param('id') id: string) {
    return this.prisma.$transaction(async (tx) => {
      const doc = await tx.doc.findUniqueOrThrow({ where: { id } });
      await tx.$queryRaw`SELECT id FROM "Folder" WHERE id = ${doc.folderId} FOR UPDATE`; // lock: parent
      return tx.doc.update({ where: { id }, data: { status: 'DONE' } });
    });
  }

  @Post('docs/:id/done-in/:folderId')
  docByInput(@Param('id') id: string, @Param('folderId') folderId: string) {
    return this.prisma.$transaction(async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Folder" WHERE id = ${folderId} FOR UPDATE`; // lock: none
      return tx.doc.update({ where: { id }, data: { status: 'DONE' } });
    });
  }

  @Post('notes/:id/done')
  note(@Param('id') id: string) {
    return this.prisma.$transaction(async (tx) => {
      const note = await tx.note.findUniqueOrThrow({ where: { id } });
      await tx.$queryRaw`SELECT id FROM "Folder" WHERE id = ${note.folderId} FOR UPDATE`; // lock: none
      return tx.note.update({ where: { id }, data: { status: 'DONE' } });
    });
  }

  @Post('cards/:id/done')
  card(@Param('id') id: string) {
    return this.prisma.$transaction(async (tx) => {
      const card = await tx.card.findUniqueOrThrow({ where: { id } });
      await tx.$queryRaw`SELECT id FROM "Folder" WHERE id = ${card.folderId} FOR UPDATE`; // lock: unknown
      return tx.card.update({ where: { id }, data: { status: 'DONE' } });
    });
  }

  @Post('cards/:id/move')
  moveCard(@Param('id') id: string, @Body() body: { folderId: string }) {
    return this.prisma.card.update({ where: { id }, data: { folderId: body.folderId } });
  }

  @Post('memos/:id/done')
  memo(@Param('id') id: string) {
    return this.prisma.$transaction(async (tx) => {
      const memo = await tx.memo.findUniqueOrThrow({ where: { id } });
      await tx.$queryRaw`SELECT id FROM "Folder" WHERE id = ${memo.folderId} FOR UPDATE`; // lock: unknown
      return tx.memo.update({ where: { id }, data: { status: 'DONE' } });
    });
  }

  @Post('memos/:id/move')
  moveMemo(@Param('id') id: string, @Body() body: { folderId: string }) {
    return this.prisma.memo.update({ where: { id }, data: { folder: { connect: { id: body.folderId } } } });
  }

  @Post('slips/:id/done')
  slip(@Param('id') id: string) {
    return this.prisma.$transaction(async (tx) => {
      const slip = await tx.slip.findUniqueOrThrow({ where: { id } });
      await tx.$queryRaw`SELECT id FROM "Folder" WHERE id = ${slip.folderId} FOR UPDATE`; // lock: unknown
      return tx.slip.update({ where: { id }, data: { status: 'DONE' } });
    });
  }

  @Post('slips/regroup')
  regroup(@Body() body: { from: string; to: string }) {
    return this.prisma.$executeRaw`UPDATE "Slip" SET "folderId" = ${body.to} WHERE "folderId" = ${body.from}`;
  }

  @Post('tags/:id/done')
  tag(@Param('id') id: string) {
    return this.prisma.$transaction(async (tx) => {
      const tag = await tx.tag.findUniqueOrThrow({ where: { id } });
      await tx.$queryRaw`SELECT id FROM "Folder" WHERE id = ${tag.folderId} FOR UPDATE`; // lock: unknown
      return tx.tag.update({ where: { id }, data: { status: 'DONE' } });
    });
  }

  @Post('tags/clear')
  clear() {
    return this.prisma.tag.deleteMany({});
  }

  @Post('pins/:id/done')
  pin(@Param('id') id: string) {
    return this.prisma.$transaction(async (tx) => {
      const pin = await tx.pin.findUnique({ where: { id } });
      await tx.$queryRaw`SELECT id FROM "Folder" WHERE id = ${pin?.folderId} FOR UPDATE`; // lock: none
      return tx.pin.update({ where: { id }, data: { status: 'DONE' } });
    });
  }

  @Post('tabs/:id/done')
  tab(@Param('id') id: string) {
    return this.prisma.$transaction(async (tx) => {
      const tab = await tx.tab.findUniqueOrThrow({ where: { id } });
      await tx.$queryRaw`SELECT id FROM "Shelf" WHERE code = ${tab.shelfCode} FOR UPDATE`; // lock: unknown
      return tx.tab.update({ where: { id }, data: { status: 'DONE' } });
    });
  }

  @Post('shelves/:code/rename')
  renameShelf(@Param('code') code: string, @Body() body: { code: string }) {
    return this.prisma.shelf.update({ where: { code }, data: { code: body.code } });
  }

  @Post('socks/:id/done')
  sock(@Param('id') id: string) {
    return this.prisma.$transaction(async (tx) => {
      const sock = await tx.sock.findUniqueOrThrow({ where: { id } });
      await tx.$queryRaw`SELECT id FROM "Drawer" WHERE id = ${sock.drawerId} FOR UPDATE`; // lock: unknown
      return tx.sock.update({ where: { id }, data: { status: 'DONE' } });
    });
  }

  @Post('dressers/:id/renumber')
  renumber(@Param('id') id: string, @Body() body: { drawerId: string; newId: string }) {
    return this.prisma.dresser.update({
      where: { id },
      data: { drawers: { update: { where: { id: body.drawerId }, data: { id: body.newId } } } },
    });
  }
}
