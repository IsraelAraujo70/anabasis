import { Body, Controller, Post } from '@nestjs/common';
import { ShowsService } from './shows.service.js';

interface CreateShowBody {
  title: string;
  startsAt: string;
  seats: string[];
}

@Controller('shows')
export class ShowsController {
  constructor(private readonly shows: ShowsService) {}

  @Post()
  create(@Body() body: CreateShowBody) {
    return this.shows.create(body.title, new Date(body.startsAt), body.seats);
  }
}
